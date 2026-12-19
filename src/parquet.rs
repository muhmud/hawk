//! Reads and writes Parquet files.
//!
//! kind        what a written column holds, which decides its Parquet type; see `Kind`
//! batch       the rows of one row group
//! marks       what the file's `hawk` metadata says of columns that hawk wrote: those
//!             of untyped text, and those of encoded values with the labels of their
//!             enums, e.g. `{"version":1,"untyped":["code"],"encoded":[],"labels":[]}`.
//!             See `Marks`.
//!
//! Reading takes from the file only the columns that a program uses; see `Lazy`. It
//! gives every column its own type: a decimal is a decimal, a date a date,
//! and a timestamp a timestamp. A group is an object, and a list or a map is a list
//! or an object.
//!
//! NOTE: a file is read from a path and not from standard input, as its footer is
//! read first.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use bigdecimal::num_bigint::BigInt;
use bigdecimal::BigDecimal;
use parquet::basic::{Compression, ConvertedType, LogicalType, Repetition, TimeUnit, Type as Physical};
use parquet::column::reader::{ColumnReader, ColumnReaderImpl};
use parquet::data_type::{
    BoolType, ByteArray, ByteArrayType, DataType, DoubleType, FixedLenByteArray, FixedLenByteArrayType, Int32Type,
    Int64Type, Int96,
};
use parquet::file::metadata::{KeyValue, RowGroupMetaData};
use parquet::file::properties::WriterProperties;
use parquet::file::reader::{FileReader, RowGroupReader, SerializedFileReader};
use parquet::file::statistics::Statistics as Stats;
use parquet::file::writer::SerializedFileWriter;
use parquet::record::Field;
use parquet::schema::types::{ColumnDescriptor, Type};

use crate::bits::Bits;
use crate::blocks::{self, Blocks, Read as Number};
use crate::chunks::{written as written_rows, Outcome};
use crate::decimal::Decimal;
use crate::format::{Cursor, Source};
use crate::io::Input;
use crate::json::Line;
use crate::partial::{tally, Partial, Tally};
use crate::record::{Layout, Record};
use crate::scalar::{Labels, Scalar};
use crate::stage::{Batch, Bounds, Chosen, Coded, Compiled, Known, Slice, Stage, Summary, Written, NULL_CODE};
use crate::value::Value;

fn epoch() -> jiff::civil::Date {
    jiff::civil::date(1970, 1, 1)
}

/// The value of a field of a row.
fn value(field: &Field) -> Value<'static> {
    let text = |text: String| Value::Str(Cow::Owned(text));
    let time = |micros: i64| {
        jiff::civil::Time::midnight()
            .checked_add(jiff::Span::new().microseconds(micros))
            .map_or(Value::Null, |time| Value::Scalar(Scalar::Time(time)))
    };
    let timestamp = |micros: i64| {
        jiff::Timestamp::from_microsecond(micros).map_or(Value::Null, |moment| Value::Scalar(Scalar::Timestamp(moment)))
    };
    match field {
        Field::Null => Value::Null,
        Field::Bool(value) => Value::Bool(*value),
        Field::Byte(value) => Value::Int(i64::from(*value)),
        Field::Short(value) => Value::Int(i64::from(*value)),
        Field::Int(value) => Value::Int(i64::from(*value)),
        Field::Long(value) => Value::Int(*value),
        Field::UByte(value) => Value::Int(i64::from(*value)),
        Field::UShort(value) => Value::Int(i64::from(*value)),
        Field::UInt(value) => Value::Int(i64::from(*value)),
        Field::ULong(value) => match i64::try_from(*value) {
            Ok(value) => Value::Int(value),
            Err(_) => Value::Scalar(Scalar::Int128(i128::from(*value))),
        },
        // A 32-bit float is read through its text, so that `0.1` is not `0.10000000149`.
        Field::Float(value) => Value::Float(value.to_string().parse().unwrap_or(f64::from(*value))),
        Field::Float16(value) => Value::Float(value.to_string().parse().unwrap_or(f64::from(*value))),
        Field::Double(value) => Value::Float(*value),
        Field::Decimal(decimal) => Value::Scalar(Scalar::Decimal(
            BigDecimal::new(BigInt::from_signed_bytes_be(decimal.data()), i64::from(decimal.scale())).into(),
        )),
        Field::Str(value) => text(value.clone()),
        Field::Bytes(bytes) => Value::Scalar(Scalar::Bytes(bytes.data().to_vec())),
        Field::Date(days) => epoch()
            .checked_add(jiff::Span::new().days(*days))
            .map_or(Value::Null, |date| Value::Scalar(Scalar::Date(date))),
        Field::TimeMillis(millis) => time(i64::from(*millis) * 1000),
        Field::TimeMicros(micros) => time(*micros),
        Field::TimestampMillis(millis) => timestamp(millis.saturating_mul(1000)),
        Field::TimestampMicros(micros) => timestamp(*micros),
        Field::Group(row) => Value::Object(
            row.get_column_iter()
                .map(|(name, field)| (name.clone(), value(field)))
                .collect(),
        ),
        Field::ListInternal(list) => Value::Array(list.elements().iter().map(value).collect()),
        Field::MapInternal(map) => Value::Object(
            map.entries()
                .iter()
                .map(|(key, field)| (value(key).text().into_owned(), value(field)))
                .collect(),
        ),
    }
}

/// What the values of a leaf column stand for, which its type in the file says.
#[derive(Clone, Copy)]
enum Held {
    Plain,
    /// An unsigned 64-bit integer, which a signed one holds the bits of.
    Unsigned,
    Text,
    Decimal(i64),
    Date,
    /// A time of day or a timestamp, counted in units of this many microseconds, or
    /// for nanoseconds this many to a microsecond as a negative number.
    Time(i64),
    Timestamp(i64),
}

impl Held {
    fn of(column: &ColumnDescriptor) -> Held {
        let unit = |unit: &TimeUnit| match unit {
            TimeUnit::MILLIS => 1000,
            TimeUnit::MICROS => 1,
            TimeUnit::NANOS => -1000,
        };
        match (column.logical_type_ref(), column.converted_type()) {
            (Some(LogicalType::Timestamp(stamp)), _) => Held::Timestamp(unit(&stamp.unit)),
            (Some(LogicalType::Time(time)), _) => Held::Time(unit(&time.unit)),
            (_, ConvertedType::TIMESTAMP_MILLIS) => Held::Timestamp(1000),
            (_, ConvertedType::TIMESTAMP_MICROS) => Held::Timestamp(1),
            (_, ConvertedType::TIME_MILLIS) => Held::Time(1000),
            (_, ConvertedType::TIME_MICROS) => Held::Time(1),
            (_, ConvertedType::DATE) => Held::Date,
            (_, ConvertedType::DECIMAL) => Held::Decimal(i64::from(column.type_scale())),
            (_, ConvertedType::UTF8 | ConvertedType::ENUM | ConvertedType::JSON) => Held::Text,
            (_, ConvertedType::UINT_64) => Held::Unsigned,
            _ => Held::Plain,
        }
    }

    fn micros(units: i64, count: i64) -> i64 {
        match units < 0 {
            true => count / -units,
            false => count.saturating_mul(units),
        }
    }

    fn whole(self, number: i64) -> Value<'static> {
        match self {
            Held::Decimal(scale) => Value::Scalar(Scalar::Decimal(Decimal::fit(i128::from(number), scale))),
            Held::Date => value(&Field::Date(number as i32)),
            Held::Time(units) => value(&Field::TimeMicros(Held::micros(units, number))),
            Held::Timestamp(units) => value(&Field::TimestampMicros(Held::micros(units, number))),
            Held::Unsigned => value(&Field::ULong(number as u64)),
            _ => Value::Int(number),
        }
    }

    fn bytes(self, bytes: &[u8]) -> Value<'static> {
        match self {
            Held::Text => Value::Str(Cow::Owned(String::from_utf8_lossy(bytes).into_owned())),
            Held::Decimal(scale) => Value::Scalar(Scalar::Decimal(
                BigDecimal::new(BigInt::from_signed_bytes_be(bytes), scale).into(),
            )),
            _ => Value::Scalar(Scalar::Bytes(bytes.to_vec())),
        }
    }
}

/// The values of a column of a row group as the file holds them. A value is made
/// into a `Value` when a row asks for it, so a row that a `where` drops costs nothing
/// for the columns the test does not use, and text is lent and not copied.
enum Values {
    Bool(Vec<bool>),
    Int32(Vec<i32>, Held, bool),
    Int64(Vec<i64>, Held),
    Int96(Vec<Int96>),
    Float(Vec<f32>),
    Double(Vec<f64>),
    Bytes(Vec<ByteArray>, Held),
    Fixed(Vec<FixedLenByteArray>, Held),
    /// The mantissas of decimals of the scale given, from a fixed-length column of at
    /// most 16 bytes.
    Decimal(Vec<i128>, i64),
    /// Text coded by the column's dictionary: the code of each value, and the text of
    /// each code; see `paged`.
    Coded(Vec<u32>, Vec<String>),
    /// A field that is a group, a list or a map; see `nested()`.
    Made(Vec<Value<'static>>),
}

/// A column of a row group: its values, and for a column that has nulls the place in
/// them of the value of each row, where `NONE` is a null.
struct Column {
    values: Values,
    places: Option<Vec<u32>>,
    /// Whether the column is untyped text, which `marks` say; its values are then
    /// `Value::Text`.
    untyped: bool,
    /// For a column of text, its codes and the place of a value with each; see
    /// `codes()`.
    coded: OnceCell<Option<(Vec<u32>, Vec<u32>)>>,
}

const NONE: u32 = u32::MAX;

impl Column {
    /// The column as a `Slice`.
    fn slice(&self) -> Slice<'_> {
        if self.untyped {
            return Slice::Other(Box::new(move |row| self.get(row).infer()));
        }
        match &self.values {
            Values::Int64(values, Held::Plain) => Slice::Int64(values.into()),
            Values::Int32(values, Held::Plain, false) => Slice::Int32(values.into()),
            Values::Double(values) => Slice::Double(values.into()),
            Values::Int64(values, Held::Decimal(scale)) => Slice::Decimal64(values.into(), *scale),
            Values::Int32(values, Held::Decimal(scale), _) => Slice::Decimal32(values.into(), *scale),
            Values::Decimal(values, scale) => Slice::Decimal128(values.into(), *scale),
            _ => Slice::Other(Box::new(move |row| self.get(row))),
        }
    }

    /// The column as codes, if it is text with few different values. A value read
    /// from a page through the dictionary shares the bytes of its entry, so the place
    /// and length of its bytes code it. Text read from another page has codes of its
    /// own.
    fn codes(&self) -> Option<Coded<'_>> {
        let coded = self.coded_text()?;
        // Untyped words that read as numbers do not stand for their text.
        // NOTE: `blocks::Columns::codes()` has the same rule.
        let strings = |coded: &Coded| {
            coded
                .words
                .iter()
                .all(|word| Value::Text(Cow::Borrowed(word)).infer() == Value::Str(Cow::Borrowed(word)))
        };
        (!self.untyped || strings(&coded)).then_some(coded)
    }

    fn coded_text(&self) -> Option<Coded<'_>> {
        if let Values::Coded(codes, words) = &self.values {
            let codes = match &self.places {
                None => Cow::Borrowed(&codes[..]),
                Some(places) => places
                    .iter()
                    .map(|place| match *place {
                        NONE => NULL_CODE,
                        place => codes[place as usize],
                    })
                    .collect(),
            };
            return Some(Coded {
                codes,
                words: words.iter().map(String::as_str).collect(),
                untyped: self.untyped,
            });
        }
        let Values::Bytes(values, Held::Text) = &self.values else {
            return None;
        };
        let (codes, firsts) = self
            .coded
            .get_or_init(|| {
                let rows = self.places.as_ref().map_or(values.len(), Vec::len);
                let mut seen: HashMap<(usize, usize), u32, foldhash::fast::FixedState> = HashMap::default();
                let mut firsts = Vec::new();
                let mut codes = Vec::with_capacity(rows);
                for row in 0..rows {
                    let place = match &self.places {
                        Some(places) if places[row] == NONE => {
                            codes.push(NULL_CODE);
                            continue;
                        }
                        Some(places) => places[row] as usize,
                        None => row,
                    };
                    let data = values[place].data();
                    let code = *seen.entry((data.as_ptr() as usize, data.len())).or_insert_with(|| {
                        firsts.push(place as u32);
                        firsts.len() as u32 - 1
                    });
                    codes.push(code);
                }
                // Text with many different values is read as quickly row by row.
                let few = firsts.len() * 4 <= rows;
                let text = firsts
                    .iter()
                    .all(|place| std::str::from_utf8(values[*place as usize].data()).is_ok());
                (few && text).then_some((codes, firsts))
            })
            .as_ref()?;
        let words = firsts
            .iter()
            .map(|place| std::str::from_utf8(values[*place as usize].data()).unwrap_or_default())
            .collect();
        Some(Coded {
            codes: Cow::Borrowed(codes),
            words,
            untyped: self.untyped,
        })
    }

    /// The rows that are null, if the column has any.
    fn nulls(&self) -> Option<Bits> {
        let places = self.places.as_ref()?;
        Some(Bits::of(places.len(), |row| places[row] == NONE))
    }

    fn is_null(&self, row: usize) -> bool {
        match &self.places {
            Some(places) => places.get(row).is_none_or(|place| *place == NONE),
            None => false,
        }
    }

    fn get(&self, row: usize) -> Value<'_> {
        let place = match &self.places {
            Some(places) => match places.get(row) {
                Some(&NONE) | None => return Value::Null,
                Some(place) => *place as usize,
            },
            None => row,
        };
        fn bytes<'a>(held: &Held, bytes: &'a [u8]) -> Value<'a> {
            match (held, std::str::from_utf8(bytes)) {
                (Held::Text, Ok(text)) => Value::Str(Cow::Borrowed(text)),
                _ => held.bytes(bytes),
            }
        }
        let value = match &self.values {
            Values::Bool(values) => values.get(place).map(|value| Value::Bool(*value)),
            Values::Int32(values, _, true) => values.get(place).map(|value| Value::Int(i64::from(*value as u32))),
            Values::Int32(values, held, false) => values.get(place).map(|value| held.whole(i64::from(*value))),
            Values::Int64(values, held) => values.get(place).map(|value| held.whole(*value)),
            Values::Int96(values) => values
                .get(place)
                .map(|value| Held::Timestamp(1).whole(value.to_micros())),
            Values::Float(values) => values.get(place).map(|number| value(&Field::Float(*number))),
            Values::Double(values) => values.get(place).map(|value| Value::Float(*value)),
            Values::Bytes(values, held) => values.get(place).map(|value| bytes(held, value.data())),
            Values::Fixed(values, held) => values.get(place).map(|value| bytes(held, value.data())),
            Values::Decimal(values, scale) => values
                .get(place)
                .map(|mantissa| Value::Scalar(Scalar::Decimal(Decimal::fit(*mantissa, *scale)))),
            Values::Coded(codes, words) => values_coded(codes, words, place),
            Values::Made(values) => values.as_slice().get(place).map(Value::borrowed),
        };
        match value {
            Some(Value::Str(text)) if self.untyped => Value::Text(text),
            value => value.unwrap_or(Value::Null),
        }
    }
}

/// The values of a column, and `Column::places` for them.
type Read<T> = (Vec<T>, Option<Vec<u32>>);

/// The values of the rows `rows` of the column that `reader` reads, or of all `total`
/// rows, and the place of each row's value if the column has nulls. The rows between
/// those wanted are skipped, which passes over whole pages without decoding them.
fn values<T: DataType>(
    reader: &mut ColumnReaderImpl<T>,
    rows: Option<&[u32]>,
    total: usize,
    nullable: i16,
) -> parquet::errors::Result<Read<T::T>> {
    let (mut values, mut levels) = (Vec::new(), Vec::new());
    let mut read = |reader: &mut ColumnReaderImpl<T>, count: usize| -> parquet::errors::Result<()> {
        let mut done = 0;
        while done < count {
            let (records, _, _) = reader.read_records(count - done, Some(&mut levels), None, &mut values)?;
            if records == 0 {
                break;
            }
            done += records;
        }
        Ok(())
    };
    match rows {
        None => read(reader, total)?,
        Some(rows) => {
            // Each run of consecutive rows is read at once.
            let (mut at, mut next) = (0, 0);
            while next < rows.len() {
                let start = rows[next] as usize;
                let mut end = start + 1;
                next += 1;
                while next < rows.len() && rows[next] as usize == end {
                    end += 1;
                    next += 1;
                }
                if start > at {
                    reader.skip_records(start - at)?;
                }
                read(reader, end - start)?;
                at = end;
            }
        }
    }
    if nullable == 0 || values.len() == levels.len() {
        return Ok((values, None));
    }
    let mut next = 0;
    let places = levels.iter().map(|level| match *level == nullable {
        true => {
            next += 1;
            next - 1
        }
        false => NONE,
    });
    Ok((values, Some(places.collect())))
}

/// The text of the value at `place` of a coded column.
fn values_coded<'a>(codes: &[u32], words: &'a [String], place: usize) -> Option<Value<'a>> {
    let word = words.get(*codes.get(place)? as usize)?;
    Some(Value::Str(Cow::Borrowed(word)))
}

/// What the file's `hawk` metadata says of its leaf columns; see `ParquetSink`.
#[derive(Default)]
struct Marks {
    untyped: Vec<bool>,
    encoded: Vec<bool>,
    labels: Labels,
}

/// The version of the `hawk` metadata that `ParquetSink` writes. A file with another
/// is read as if it had none.
const MARKS_VERSION: u64 = 1;

impl Marks {
    /// The marks of a file whose metadata is `metadata`. Metadata that hawk did not
    /// write, or that does not parse, marks nothing.
    fn of(metadata: &parquet::file::metadata::FileMetaData) -> Marks {
        let schema = metadata.schema_descr();
        let leaves = schema.num_columns();
        let text = metadata
            .key_value_metadata()
            .and_then(|pairs| pairs.iter().find(|pair| pair.key == "hawk"))
            .and_then(|pair| pair.value.as_deref());
        let Some(marks) = text.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok()) else {
            return Marks::default();
        };
        if marks["version"].as_u64() != Some(MARKS_VERSION) {
            return Marks::default();
        }
        let named = |key: &str| -> Vec<bool> {
            let names: Vec<&str> = marks[key]
                .as_array()
                .map(|names| names.iter().filter_map(serde_json::Value::as_str).collect())
                .unwrap_or_default();
            (0..leaves)
                .map(|leaf| {
                    let column = schema.column(leaf);
                    column.max_def_level() <= 1 && names.contains(&column.name())
                })
                .collect()
        };
        let labels = marks["labels"]
            .as_array()
            .map(|lists| {
                lists
                    .iter()
                    .map(|list| {
                        list.as_array()
                            .map(|labels| {
                                labels
                                    .iter()
                                    .filter_map(|label| label.as_str().map(String::from))
                                    .collect()
                            })
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        Marks {
            untyped: named("untyped"),
            encoded: named("encoded"),
            labels: Labels::of(labels),
        }
    }

    /// Whether the file's statistics on `leaf` order its values as hawk does. Those of
    /// untyped text order it as text, and those of encoded values as bytes.
    fn ordered(&self, leaf: usize) -> bool {
        !self.untyped.get(leaf).copied().unwrap_or(false) && !self.encoded.get(leaf).copied().unwrap_or(false)
    }

    /// `column`, read from `leaf`, as the marks say to read it. An encoded value that
    /// does not decode is its bytes.
    fn apply(&self, leaf: usize, mut column: Column) -> Column {
        column.untyped = self.untyped.get(leaf).copied().unwrap_or(false);
        if self.encoded.get(leaf).copied().unwrap_or(false) {
            if let Values::Bytes(values, _) = &column.values {
                let decoded = values
                    .iter()
                    .map(|value| {
                        crate::rows::decoded(value.data(), &self.labels)
                            .unwrap_or_else(|| Value::Scalar(Scalar::Bytes(value.data().to_vec())))
                    })
                    .collect();
                column.values = Values::Made(decoded);
            }
        }
        column
    }
}

/// The leaf column `leaf` of `group`, for the rows `rows` or for all of them, read as
/// `marks` say.
fn leaf(
    group: &dyn RowGroupReader,
    leaf: usize,
    rows: Option<&[u32]>,
    marks: &Marks,
) -> parquet::errors::Result<Column> {
    guarded(|| unmarked(group, leaf, rows)).map(|column| marks.apply(leaf, column))
}

/// Runs `read`, which reads with the `parquet` crate, and gives a panic in it as an
/// error. Some damaged files make the crate panic, such as a page coded with a
/// dictionary that a column chunk does not have.
fn guarded(read: impl FnOnce() -> parquet::errors::Result<Column>) -> parquet::errors::Result<Column> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_or_else(|panic| {
        let message = (panic.downcast_ref::<&str>().copied())
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("the file is damaged");
        Err(parquet::errors::ParquetError::General(message.to_string()))
    })
}

/// The leaf column `leaf` of `group` as its type in the file says.
fn unmarked(group: &dyn RowGroupReader, leaf: usize, rows: Option<&[u32]>) -> parquet::errors::Result<Column> {
    let metadata = group.metadata();
    let column = metadata.column(leaf).column_descr_ptr();
    let (total, nullable, held) = (metadata.num_rows() as usize, column.max_def_level(), Held::of(&column));
    let unsigned = column.converted_type() == ConvertedType::UINT_32;
    let paged = match (column.physical_type(), held) {
        (Physical::BYTE_ARRAY, Held::Text) => Some(paged::Kind::Text),
        (Physical::INT64, held) => Some(paged::Kind::Whole(8, held, false)),
        (Physical::INT32, held) => Some(paged::Kind::Whole(4, held, unsigned)),
        (Physical::FIXED_LEN_BYTE_ARRAY, Held::Decimal(scale)) if (1..=16).contains(&column.type_length()) => {
            Some(paged::Kind::Decimal(column.type_length() as usize, scale))
        }
        _ => None,
    };
    if let Some(kind) = paged.filter(|_| rows.is_none() && column.max_rep_level() == 0 && nullable <= 1) {
        if let Some(column) = paged::column(group, leaf, total, nullable, kind) {
            return Ok(column);
        }
    }
    macro_rules! read {
        ($reader:expr, $make:expr) => {{
            let (values, places) = values(&mut $reader, rows, total, nullable)?;
            Column {
                values: $make(values),
                places,
                untyped: false,
                coded: OnceCell::new(),
            }
        }};
    }
    Ok(match group.get_column_reader(leaf)? {
        ColumnReader::BoolColumnReader(mut reader) => read!(reader, Values::Bool),
        ColumnReader::Int32ColumnReader(mut reader) => read!(reader, |values| Values::Int32(values, held, unsigned)),
        ColumnReader::Int64ColumnReader(mut reader) => read!(reader, |values| Values::Int64(values, held)),
        ColumnReader::Int96ColumnReader(mut reader) => read!(reader, Values::Int96),
        ColumnReader::FloatColumnReader(mut reader) => read!(reader, Values::Float),
        ColumnReader::DoubleColumnReader(mut reader) => read!(reader, Values::Double),
        ColumnReader::ByteArrayColumnReader(mut reader) => read!(reader, |values| Values::Bytes(values, held)),
        ColumnReader::FixedLenByteArrayColumnReader(mut reader) => {
            read!(reader, |values: Vec<FixedLenByteArray>| match held {
                Held::Decimal(scale) if values.iter().all(|value| value.len() <= 16) => {
                    Values::Decimal(values.iter().map(|value| mantissa(value.data())).collect(), scale)
                }
                _ => Values::Fixed(values, held),
            })
        }
    })
}

/// Reading a column page by page, for the columns that the column reader makes slowly:
/// text coded by a dictionary, which it gives as a value for every row, decimals of up
/// to 16 bytes, which it gives as an allocation for every row, and whole numbers in
/// plain or dictionary pages.
///
/// Glossary:
///   levels   whether each row of a column that may be null has a value: its definition
///            levels, of which 1 is a value and 0 a null
///   hybrid   Parquet's run-length and bit-packed encoding of levels and codes
///
/// NOTE: a page in any other form, such as a column of text whose dictionary grew too
/// large and that goes on in plain pages, or whole numbers in `DELTA_BINARY_PACKED`,
/// gives `None`, and the column is read by the column reader.
mod paged {
    use parquet::basic::Encoding;
    use parquet::column::page::Page;
    use parquet::file::reader::RowGroupReader;

    use super::{mantissa, Column, Held, Values, NONE};
    use crate::bits::Bits;

    #[derive(Clone, Copy)]
    pub enum Kind {
        Text,
        /// Decimals of this many bytes and this scale.
        Decimal(usize, i64),
        /// Whole numbers of 4 or 8 bytes, held as `Held` says, and whether 4 bytes are
        /// unsigned.
        Whole(usize, Held, bool),
    }

    /// The values a column's pages have given.
    enum Read {
        Codes(Vec<u32>),
        Mantissas(Vec<i128>),
        Wholes(Vec<i64>),
    }

    /// What the dictionary page of a column holds.
    enum Dictionary {
        Words(Vec<String>),
        Mantissas(Vec<i128>),
        Wholes(Vec<i64>),
    }

    /// The whole numbers of `bytes` bytes each, little-endian, that `data` holds.
    fn wholes(data: &[u8], bytes: usize) -> impl Iterator<Item = i64> + '_ {
        data.chunks_exact(bytes).map(move |chunk| match bytes {
            4 => i64::from(i32::from_le_bytes(chunk.try_into().unwrap_or_default())),
            _ => i64::from_le_bytes(chunk.try_into().unwrap_or_default()),
        })
    }

    /// The column `leaf` of `group`, of `total` rows, whose values are of `kind`, if
    /// every page of it is in a form read here.
    pub fn column(group: &dyn RowGroupReader, leaf: usize, total: usize, nullable: i16, kind: Kind) -> Option<Column> {
        let pages = group.get_column_page_reader(leaf).ok()?;
        let mut dictionary = None;
        let mut read = match kind {
            Kind::Text => Read::Codes(Vec::with_capacity(total)),
            Kind::Decimal(..) => Read::Mantissas(Vec::with_capacity(total)),
            Kind::Whole(..) => Read::Wholes(Vec::with_capacity(total)),
        };
        let mut levels = Bits::zeros(0);
        // The values of a page are those of its rows that are not null.
        let mut present;
        let mut pages = pages.into_iter();
        loop {
            let Some(page) = pages.next() else { break };
            let (data, _, encoding) = match page.ok()? {
                Page::DictionaryPage {
                    buf,
                    num_values,
                    encoding,
                    ..
                } => {
                    if !matches!(encoding, Encoding::PLAIN | Encoding::PLAIN_DICTIONARY) {
                        return None;
                    }
                    dictionary = Some(plain_dictionary(&buf, num_values as usize, kind)?);
                    continue;
                }
                Page::DataPage {
                    buf,
                    num_values,
                    encoding,
                    def_level_encoding,
                    ..
                } => {
                    let count = num_values as usize;
                    present = count;
                    let mut start = 0;
                    if nullable == 1 {
                        if def_level_encoding != Encoding::RLE {
                            return None;
                        }
                        let length = u32::from_le_bytes(buf.get(..4)?.try_into().ok()?) as usize;
                        present = flags(buf.get(4..4 + length)?, count, &mut levels)?;
                        start = 4 + length;
                    }
                    (buf.slice(start..), count, encoding)
                }
                Page::DataPageV2 {
                    buf,
                    num_values,
                    encoding,
                    def_levels_byte_len,
                    rep_levels_byte_len,
                    ..
                } => {
                    if rep_levels_byte_len != 0 {
                        return None;
                    }
                    let count = num_values as usize;
                    let length = def_levels_byte_len as usize;
                    present = count;
                    if nullable == 1 {
                        present = flags(buf.get(..length)?, count, &mut levels)?;
                    }
                    (buf.slice(length..), count, encoding)
                }
            };
            match (encoding, &mut read, &dictionary) {
                (Encoding::RLE_DICTIONARY | Encoding::PLAIN_DICTIONARY, read, Some(dictionary)) => {
                    let width = *data.first()?;
                    let codes = hybrid(data.get(1..)?, width, present)?;
                    match (read, dictionary) {
                        (Read::Codes(found), Dictionary::Words(words)) => {
                            if codes.iter().any(|code| *code as usize >= words.len()) {
                                return None;
                            }
                            found.extend(codes);
                        }
                        (Read::Mantissas(found), Dictionary::Mantissas(mantissas)) => {
                            for code in codes {
                                found.push(*mantissas.get(code as usize)?);
                            }
                        }
                        (Read::Wholes(found), Dictionary::Wholes(wholes)) => {
                            if codes.iter().any(|code| *code as usize >= wholes.len()) {
                                return None;
                            }
                            found.extend(codes.iter().map(|code| wholes[*code as usize]));
                        }
                        _ => return None,
                    }
                }
                (Encoding::PLAIN, Read::Mantissas(found), _) => {
                    let Kind::Decimal(length, _) = kind else {
                        return None;
                    };
                    let bytes = data.get(..present * length)?;
                    found.extend(bytes.chunks_exact(length).map(mantissa));
                }
                (Encoding::PLAIN, Read::Wholes(found), _) => {
                    let Kind::Whole(bytes, ..) = kind else {
                        return None;
                    };
                    found.extend(wholes(data.get(..present * bytes)?, bytes));
                }
                _ => return None,
            }
        }
        if nullable == 1 && levels.len() != total {
            return None;
        }
        let present = match nullable {
            1 => levels.count(),
            _ => total,
        };
        let places = (present < total).then(|| {
            let mut next = 0;
            (0..total)
                .map(|row| match levels.get(row) {
                    true => {
                        next += 1;
                        next - 1
                    }
                    false => NONE,
                })
                .collect::<Vec<u32>>()
        });
        let values = match (read, dictionary, kind) {
            (Read::Codes(codes), Some(Dictionary::Words(words)), _) if codes.len() == present => {
                Values::Coded(codes, words)
            }
            (Read::Mantissas(mantissas), _, Kind::Decimal(_, scale)) if mantissas.len() == present => {
                Values::Decimal(mantissas, scale)
            }
            (Read::Wholes(wholes), _, Kind::Whole(8, held, _)) if wholes.len() == present => {
                Values::Int64(wholes, held)
            }
            // Each came from 4 bytes, so each fits.
            (Read::Wholes(wholes), _, Kind::Whole(_, held, unsigned)) if wholes.len() == present => {
                Values::Int32(wholes.into_iter().map(|whole| whole as i32).collect(), held, unsigned)
            }
            _ => return None,
        };
        Some(Column {
            values,
            places,
            untyped: false,
            coded: Default::default(),
        })
    }

    /// The values of a dictionary page of `count` values in the plain encoding.
    fn plain_dictionary(mut data: &[u8], count: usize, kind: Kind) -> Option<Dictionary> {
        Some(match kind {
            Kind::Text => {
                let mut words = Vec::with_capacity(count);
                for _ in 0..count {
                    let length = u32::from_le_bytes(data.get(..4)?.try_into().ok()?) as usize;
                    words.push(std::str::from_utf8(data.get(4..4 + length)?).ok()?.to_string());
                    data = &data[4 + length..];
                }
                Dictionary::Words(words)
            }
            Kind::Decimal(length, _) => {
                Dictionary::Mantissas(data.get(..count * length)?.chunks_exact(length).map(mantissa).collect())
            }
            Kind::Whole(bytes, ..) => Dictionary::Wholes(wholes(data.get(..count * bytes)?, bytes).collect()),
        })
    }

    /// Adds to `levels` the `count` levels of 1 bit that `data` holds in the hybrid
    /// encoding, and gives how many are 1. The bytes of a packed group of them are the
    /// words of `Bits`.
    pub fn flags(mut data: &[u8], count: usize, levels: &mut Bits) -> Option<usize> {
        let mut done = 0;
        let mut ones = 0;
        while done < count {
            let header = header(&mut data)?;
            let left = count - done;
            if header & 1 == 0 {
                let (value, rest) = data.split_first()?;
                data = rest;
                let run = ((header >> 1) as usize).min(left);
                levels.push_run(*value == 1, run);
                ones += if *value == 1 { run } else { 0 };
                done += run;
            } else {
                let groups = (header >> 1) as usize;
                let packed = data.get(..groups)?;
                data = &data[groups..];
                let mut take = (groups * 8).min(left);
                done += take;
                for bytes in packed.chunks(8) {
                    let mut word = [0u8; 8];
                    word[..bytes.len()].copy_from_slice(bytes);
                    let some = take.min(64);
                    let word = u64::from_le_bytes(word);
                    levels.push(word, some);
                    ones += (word & if some == 64 { u64::MAX } else { (1 << some) - 1 }).count_ones() as usize;
                    take -= some;
                    if take == 0 {
                        break;
                    }
                }
            }
        }
        Some(ones)
    }

    /// The header of a run of the hybrid encoding, a varint, taken from the front of
    /// `data`.
    fn header(data: &mut &[u8]) -> Option<u64> {
        let mut header = 0u64;
        let mut shift = 0;
        loop {
            let (byte, rest) = data.split_first()?;
            *data = rest;
            header |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(header);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    }

    /// `count` values of `width` bits that `data` holds in the hybrid encoding: runs of one
    /// value, and groups of eight values packed from the lowest bit.
    pub fn hybrid(mut data: &[u8], width: u8, count: usize) -> Option<Vec<u32>> {
        if width > 32 {
            return None;
        }
        let width = usize::from(width);
        let mut found = Vec::with_capacity(count);
        while found.len() < count {
            let header = header(&mut data)?;
            let left = count - found.len();
            if header & 1 == 0 {
                let run = (header >> 1) as usize;
                let bytes = width.div_ceil(8);
                let mut value = [0u8; 4];
                value[..bytes].copy_from_slice(data.get(..bytes)?);
                data = &data[bytes..];
                found.extend(std::iter::repeat_n(u32::from_le_bytes(value), run.min(left)));
            } else {
                let groups = (header >> 1) as usize;
                let packed = data.get(..groups * width)?;
                data = &data[groups * width..];
                let mask = if width == 32 {
                    u32::MAX as u64
                } else {
                    (1u64 << width) - 1
                };
                let take = (groups * 8).min(left);
                if width == 0 {
                    found.extend(std::iter::repeat_n(0, take));
                    continue;
                }
                // A group of 8 values of at most 8 bits is one word of `width` bytes.
                if width <= 8 {
                    for group in packed.chunks_exact(width).take(take.div_ceil(8)) {
                        let mut word = [0u8; 8];
                        word[..width].copy_from_slice(group);
                        let word = u64::from_le_bytes(word);
                        let some = (count - found.len()).min(8);
                        found.extend((0..some).map(|place| ((word >> (place * width)) & mask) as u32));
                    }
                    continue;
                }
                // A value is read from the 8 bytes at its first byte, which hold all
                // of its bits as it has at most 32, copied only near the end.
                let window = |start: usize| -> u64 {
                    match packed.get(start..start + 8) {
                        Some(bytes) => u64::from_le_bytes(bytes.try_into().unwrap_or_default()),
                        None => {
                            let mut window = [0u8; 8];
                            window[..packed.len() - start].copy_from_slice(&packed[start..]);
                            u64::from_le_bytes(window)
                        }
                    }
                };
                found.extend((0..(groups * 8).min(left)).map(|place| {
                    let bit = place * width;
                    ((window(bit / 8) >> (bit % 8)) & mask) as u32
                }));
            }
        }
        Some(found)
    }
}

/// The whole number that at most 16 bytes hold, most significant first and in two's
/// complement, as Parquet writes the mantissa of a decimal.
fn mantissa(bytes: &[u8]) -> i128 {
    let negative = bytes.first().is_some_and(|byte| byte & 0x80 != 0);
    let mut wide = [if negative { 0xff } else { 0 }; 16];
    wide[16 - bytes.len()..].copy_from_slice(bytes);
    i128::from_be_bytes(wide)
}

/// The values of the field `field` of the file's rows in `group`, a value to a row,
/// for a field that is a group, a list or a map.
fn nested(
    group: &dyn RowGroupReader,
    schema: &Type,
    field: usize,
    rows: Option<&[u32]>,
) -> parquet::errors::Result<Column> {
    guarded(|| {
        let only = Type::group_type_builder(schema.name())
            .with_fields(vec![schema.get_fields()[field].clone()])
            .build()?;
        let values = group
            .get_row_iter(Some(only))?
            .map(|row| {
                Ok(row?
                    .get_column_iter()
                    .next()
                    .map_or(Value::Null, |(_, field)| value(field)))
            })
            .collect::<parquet::errors::Result<Vec<_>>>()?;
        let values = match rows {
            None => values,
            Some(rows) => rows.iter().map(|row| values[*row as usize].clone()).collect(),
        };
        Ok(Column {
            values: Values::Made(values),
            places: None,
            untyped: false,
            coded: OnceCell::new(),
        })
    })
}

/// Reads the column at a position of a row group, for the rows given in order or for
/// every row.
type Load<'a> = dyn Fn(usize, Option<&[u32]>) -> parquet::errors::Result<Column> + 'a;

/// One row of a row group, which reads a column when a field of it is first asked
/// for. A program that uses two columns of twenty has only those two read.
struct Lazy<'a> {
    columns: &'a [OnceCell<Column>],
    row: usize,
    /// Reads the column at a position. A failure is kept in `failure`, and the field
    /// asked for is then null.
    load: &'a Load<'a>,
    failure: &'a RefCell<Option<parquet::errors::ParquetError>>,
}

impl Record for Lazy<'_> {
    fn len(&self) -> usize {
        self.columns.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        let Some(column) = self.columns.get(position) else {
            return Value::Null;
        };
        if column.get().is_none() {
            match (self.load)(position, None) {
                Ok(read) => drop(column.set(read)),
                Err(error) => {
                    self.failure.borrow_mut().get_or_insert(error);
                    return Value::Null;
                }
            }
        }
        column.get().map_or(Value::Null, |column| column.get(self.row))
    }
}

/// The rows of a row group as columns, for a stage that takes them whole; see
/// `Stage::batch()`.
struct Whole<'a> {
    columns: &'a [OnceCell<Column>],
    rows: usize,
    load: &'a Load<'a>,
    failure: &'a RefCell<Option<parquet::errors::ParquetError>>,
    cursor: &'a Cursor,
    /// The row the cursor is on, as a place in the batch. It is -1 before the first.
    current: Cell<i64>,
    /// The positions of the columns a `Picked` has read.
    picked: &'a RefCell<Vec<usize>>,
}

impl Whole<'_> {
    fn record(&self, row: usize) -> Lazy<'_> {
        Lazy {
            columns: self.columns,
            row,
            load: self.load,
            failure: self.failure,
        }
    }
}

impl Batch for Whole<'_> {
    fn rows(&self) -> usize {
        self.rows
    }

    fn column(&self, position: usize) -> Result<Slice<'_>> {
        let cell = self.columns.get(position).context("the row group has no such column")?;
        if cell.get().is_none() {
            match (self.load)(position, None) {
                Ok(column) => drop(cell.set(column)),
                Err(error) => {
                    self.failure.borrow_mut().get_or_insert(error);
                    bail!("a column could not be read");
                }
            }
        }
        Ok(cell.get().expect("set above").slice())
    }

    fn codes(&self, position: usize) -> Option<Coded<'_>> {
        self.column(position).ok()?;
        self.columns.get(position)?.get()?.codes()
    }

    fn value(&self, position: usize, row: usize) -> Value<'_> {
        let Some(cell) = self.columns.get(position) else {
            return Value::Null;
        };
        // A `Lazy` cannot lend a value for longer than it lives, so it only loads the
        // column, and the value is read here.
        if cell.get().is_none() && self.record(row).get(position) == Value::Null {
            return Value::Null;
        }
        cell.get().map_or(Value::Null, |column| column.get(row))
    }

    fn is_null(&self, position: usize, row: usize) -> bool {
        match self.columns.get(position).and_then(OnceCell::get) {
            Some(column) => column.is_null(row),
            None => self.value(position, row) == Value::Null,
        }
    }

    fn nulls(&self, position: usize) -> Option<Bits> {
        self.columns.get(position)?.get()?.nulls()
    }

    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        self.cursor.skip(row as i64 - self.current.replace(row as i64));
        stage.push(&self.record(row))
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
        self.cursor.skip(row as i64 - self.current.replace(row as i64));
        f(&self.record(row))
    }

    /// Picks rows when they are at most a quarter of the batch. More are read as
    /// quickly whole.
    fn pick<'s>(&'s self, rows: &'s [u32]) -> Option<Box<dyn Batch + 's>> {
        (rows.len() * 4 <= self.rows).then(|| {
            Box::new(Picked {
                whole: self,
                chosen: Chosen { batch: self, rows },
                columns: self.columns.iter().map(|_| OnceCell::new()).collect(),
            }) as Box<dyn Batch + 's>
        })
    }
}

/// Some rows of a `Whole`, which reads a column the `Whole` has not read for those
/// rows alone; see `values()`.
struct Picked<'a> {
    whole: &'a Whole<'a>,
    /// The rows, which give the columns the `Whole` has read.
    chosen: Chosen<'a>,
    columns: Vec<OnceCell<Column>>,
}

impl Picked<'_> {
    /// The column at `position` for the picked rows, or `None` if the `Whole` has
    /// read it or it could not be read.
    fn own(&self, position: usize) -> Option<&Column> {
        if self.whole.columns.get(position)?.get().is_some() {
            return None;
        }
        let cell = self.columns.get(position)?;
        if cell.get().is_none() {
            match (self.whole.load)(position, Some(self.chosen.rows)) {
                Ok(column) => {
                    self.whole.picked.borrow_mut().push(position);
                    drop(cell.set(column));
                }
                Err(error) => {
                    self.whole.failure.borrow_mut().get_or_insert(error);
                    return None;
                }
            }
        }
        cell.get()
    }
}

impl Batch for Picked<'_> {
    fn rows(&self) -> usize {
        self.chosen.rows.len()
    }

    fn column(&self, position: usize) -> Result<Slice<'_>> {
        match self.own(position) {
            Some(column) => Ok(column.slice()),
            None if self.whole.failure.borrow().is_some() => bail!("a column could not be read"),
            None => self.chosen.column(position),
        }
    }

    fn value(&self, position: usize, row: usize) -> Value<'_> {
        match self.own(position) {
            Some(column) => column.get(row),
            None => self.chosen.value(position, row),
        }
    }

    fn is_null(&self, position: usize, row: usize) -> bool {
        match self.own(position) {
            Some(column) => column.is_null(row),
            None => self.chosen.is_null(position, row),
        }
    }

    fn nulls(&self, position: usize) -> Option<Bits> {
        self.own(position)?.nulls()
    }

    fn codes(&self, position: usize) -> Option<Coded<'_>> {
        match self.own(position) {
            Some(column) => column.codes(),
            None => self.chosen.codes(position),
        }
    }

    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        let place = self.chosen.rows[row] as i64;
        self.whole.cursor.skip(place - self.whole.current.replace(place));
        stage.push(&PickedRow { picked: self, row })
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
        let place = self.chosen.rows[row] as i64;
        self.whole.cursor.skip(place - self.whole.current.replace(place));
        f(&PickedRow { picked: self, row })
    }
}

/// One row of a `Picked`.
struct PickedRow<'a> {
    picked: &'a Picked<'a>,
    row: usize,
}

impl Record for PickedRow<'_> {
    fn len(&self) -> usize {
        self.picked.columns.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.picked.value(position, self.row)
    }
}

/// Offers the rows of a row group to `stage` as a batch, else pushes them one by one,
/// and gives whether the stage is done.
fn run(
    held: &[OnceCell<Column>],
    rows: usize,
    load: &Load<'_>,
    cursor: &Cursor,
    stage: &mut dyn Stage,
    input: &Input,
    picked: &RefCell<Vec<usize>>,
) -> Result<bool> {
    let failed = |error: parquet::errors::ParquetError| anyhow!("cannot read {input}: {error}");
    let failure = RefCell::new(None);
    let whole = Whole {
        columns: held,
        rows,
        load,
        failure: &failure,
        cursor,
        current: Cell::new(-1),
        picked,
    };
    let taken = stage.batch(&whole);
    if let Some(error) = failure.borrow_mut().take() {
        return Err(failed(error));
    }
    let taken = taken?;
    if taken {
        cursor.skip(rows as i64 - 1 - whole.current.get());
        return Ok(stage.done());
    }
    for row in 0..rows {
        cursor.advance();
        stage.push(&Lazy {
            columns: held,
            row,
            load,
            failure: &failure,
        })?;
        if let Some(error) = failure.borrow_mut().take() {
            return Err(failed(error));
        }
        if stage.done() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The row groups after the first that is read of a file, decoded by `threads`
/// threads, each of which opens the file itself. They keep at most two row groups a
/// thread ahead of the one being read.
///
/// NOTE: a column that is not wanted, or that failed to decode, is left for
/// `Lazy` to read, which reports any failure as the row path would.
struct Ahead {
    shared: Arc<(Mutex<Queue>, Condvar)>,
    decoded: Receiver<(usize, Decoded)>,
    early: HashMap<usize, Decoded>,
    width: usize,
}

/// What the threads of `Ahead` decode: the row groups from `first` on that are not
/// `skipped`, and of each the columns `wanted`, which a `partial` may add to.
struct Plan {
    first: usize,
    groups: usize,
    skipped: Arc<Vec<bool>>,
    wanted: Vec<bool>,
    /// What the stages ask to have worked out of each row group; see `tally()`.
    partial: Option<Partial>,
    /// The tests and output of the stages, for a row group to be written on its
    /// thread when it has no tally; see `chunks::written()`.
    compiled: Option<Compiled>,
    /// The columns of the file, by name.
    layout: Layout,
    marks: Arc<Marks>,
}

/// The statistics of a row group, as a `Summary` of its rows by field.
struct Statistics<'a> {
    group: &'a RowGroupMetaData,
    leaves: &'a [Option<usize>],
    marks: &'a Marks,
}

impl Summary for Statistics<'_> {
    fn column(&self, position: usize) -> Option<Known> {
        let leaf = (*self.leaves.get(position)?)?;
        if !self.marks.ordered(leaf) {
            return None;
        }
        let column = self.group.column(leaf);
        let statistics = column.statistics()?;
        let nulls = statistics.null_count_opt()?;
        if nulls >= self.group.num_rows() as u64 {
            return Some(Known {
                bounds: None,
                nulls: true,
            });
        }
        Some(Known {
            bounds: Some(bounds(column, statistics)?),
            nulls: nulls > 0,
        })
    }
}

/// The bounds of the values of a column chunk that are not null.
fn bounds(column: &parquet::file::metadata::ColumnChunkMetaData, statistics: &Stats) -> Option<Bounds> {
    // Statistics from before the order of each type was set may be in another
    // order.
    if statistics.is_min_max_deprecated() {
        return None;
    }
    let described = column.column_descr();
    let signed = !matches!(
        described.converted_type(),
        ConvertedType::UINT_8 | ConvertedType::UINT_16 | ConvertedType::UINT_32 | ConvertedType::UINT_64
    );
    match (statistics, Held::of(described)) {
        (Stats::Int64(values), Held::Plain) if signed => Some(Bounds::Int(*values.min_opt()?, *values.max_opt()?)),
        (Stats::Int32(values), Held::Plain) if signed => Some(Bounds::Int(
            i64::from(*values.min_opt()?),
            i64::from(*values.max_opt()?),
        )),
        (Stats::Int64(values), Held::Decimal(scale)) => Some(Bounds::Decimal(
            i128::from(*values.min_opt()?),
            i128::from(*values.max_opt()?),
            scale,
        )),
        (Stats::Int32(values), Held::Decimal(scale)) => Some(Bounds::Decimal(
            i128::from(*values.min_opt()?),
            i128::from(*values.max_opt()?),
            scale,
        )),
        (Stats::FixedLenByteArray(values), Held::Decimal(scale)) => {
            let (low, high) = (values.min_opt()?.data(), values.max_opt()?.data());
            (low.len() <= 16 && high.len() <= 16).then(|| Bounds::Decimal(mantissa(low), mantissa(high), scale))
        }
        (Stats::Double(values), Held::Plain) => Some(Bounds::Float(*values.min_opt()?, *values.max_opt()?)),
        (Stats::ByteArray(values), Held::Text) => Some(Bounds::Text(
            values.min_opt()?.data().to_vec(),
            values.max_opt()?.data().to_vec(),
        )),
        _ => None,
    }
}

/// What a thread of `Ahead` made of a row group: the columns it decoded, each by
/// `leaf()`, its tally if it was worked out, and else its rows as the stages write them
/// if they were.
struct Decoded(Vec<OnceCell<Column>>, Option<Tally>, Option<Written>);

// SAFETY: a `Column` holds values that are not `Send` only in `Values::Made`, which
// `nested()` makes and `leaf()` never does.
unsafe impl Send for Decoded {}

/// The row groups that the threads of `Ahead` have claimed and the reader has taken.
struct Queue {
    claimed: usize,
    taken: usize,
    stop: bool,
}

impl Ahead {
    fn start<'scope>(
        scope: &'scope std::thread::Scope<'scope, '_>,
        path: &'scope std::path::Path,
        threads: usize,
        plan: Plan,
        leaves: &'scope [Option<usize>],
    ) -> Ahead {
        let shared = Arc::new((
            Mutex::new(Queue {
                claimed: plan.first,
                taken: plan.first,
                stop: false,
            }),
            Condvar::new(),
        ));
        let (send, decoded) = std::sync::mpsc::channel();
        let plan = Arc::new(plan);
        let groups = plan.groups;
        for _ in 0..threads {
            let (shared, send, plan) = (shared.clone(), send.clone(), plan.clone());
            let stopper = crate::io::Stopper::obeyed();
            scope.spawn(move || {
                stopper.obey();
                let Ok(reader) = File::open(path)
                    .map_err(drop)
                    .and_then(|file| SerializedFileReader::new(file).map_err(drop))
                else {
                    return;
                };
                loop {
                    let number = {
                        let (queue, wake) = &*shared;
                        let mut queue = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        while !queue.stop && queue.claimed < groups && queue.claimed >= queue.taken + 2 * threads {
                            queue = wake.wait(queue).unwrap_or_else(|poisoned| poisoned.into_inner());
                        }
                        if queue.stop || queue.claimed >= groups {
                            return;
                        }
                        queue.claimed += 1;
                        queue.claimed - 1
                    };
                    if plan.skipped[number] {
                        continue;
                    }
                    let held: Vec<OnceCell<Column>> = leaves.iter().map(|_| OnceCell::new()).collect();
                    let mut tallied = None;
                    let mut written = None;
                    if let Ok(group) = reader.get_row_group(number) {
                        for (field, cell) in held.iter().enumerate().filter(|(field, _)| plan.wanted[*field]) {
                            if let Some(Ok(column)) =
                                leaves[field].map(|column| leaf(group.as_ref(), column, None, &plan.marks))
                            {
                                // Text is coded here, off the program's thread.
                                column.codes();
                                let _ = cell.set(column);
                            }
                        }
                        if plan.partial.is_some() || plan.compiled.is_some() {
                            // Only leaf columns are read here; see `Decoded`.
                            let load = |field: usize, rows: Option<&[u32]>| match leaves[field] {
                                Some(column) => leaf(group.as_ref(), column, rows, &plan.marks),
                                None => Err(parquet::errors::ParquetError::General("a nested column".into())),
                            };
                            let (failure, cursor, picked) = (RefCell::new(None), Cursor::default(), RefCell::default());
                            let whole = Whole {
                                columns: &held,
                                rows: group.metadata().num_rows() as usize,
                                load: &load,
                                failure: &failure,
                                cursor: &cursor,
                                current: Cell::new(-1),
                                picked: &picked,
                            };
                            if let Some(partial) = &plan.partial {
                                tallied = tally(partial, &whole);
                            }
                            if let (None, Some(compiled)) = (&tallied, &plan.compiled) {
                                if let Outcome::Written(made) =
                                    written_rows(&whole, compiled, &plan.layout, &plan.layout)
                                {
                                    written = Some(made);
                                }
                            }
                            // A column that failed to read is left for the program's
                            // thread to fail on, as the row path would.
                            if failure.borrow().is_some() {
                                (tallied, written) = (None, None);
                            }
                        }
                    }
                    if send.send((number, Decoded(held, tallied, written))).is_err() {
                        return;
                    }
                }
            });
        }
        Ahead {
            shared,
            decoded,
            early: HashMap::new(),
            width: leaves.len(),
        }
    }

    /// The columns of row group `number`, as far as they were decoded, and its tally
    /// if it was worked out.
    fn take(&mut self, number: usize) -> Decoded {
        let held = loop {
            if let Some(held) = self.early.remove(&number) {
                break held;
            }
            match self.decoded.recv() {
                Ok((decoded, held)) if decoded == number => break held,
                Ok((decoded, held)) => drop(self.early.insert(decoded, held)),
                // Every thread failed to open the file, so the reader decodes it.
                Err(_) => break Decoded((0..self.width).map(|_| OnceCell::new()).collect(), None, None),
            }
        };
        self.passed(number);
        held
    }

    /// Notes that the reader is past row group `number`, so that the threads may decode
    /// further ahead.
    ///
    /// NOTE: the reader calls this for a skipped row group too, as the threads send
    /// nothing for one and wait for the reader to pass it.
    fn passed(&self, number: usize) {
        let (queue, wake) = &*self.shared;
        let mut queue = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.taken = queue.taken.max(number + 1);
        drop(queue);
        wake.notify_all();
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        let (queue, wake) = &*self.shared;
        queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).stop = true;
        wake.notify_all();
    }
}

/// Pushes every row of every input of `source` into `stage`. The inputs must have the
/// same columns.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    let mut columns: Option<Vec<String>> = None;
    for input in &source.inputs {
        let Input::File(path) = input else {
            bail!("a Parquet file is read from a file, not from {input}");
        };
        let failed = |error: parquet::errors::ParquetError| anyhow!("cannot read {input}: {error}");
        let file = File::open(path).with_context(|| format!("cannot open {input}"))?;
        let reader = SerializedFileReader::new(file).map_err(failed)?;
        let described = reader.metadata().file_metadata().schema_descr_ptr();
        let marks = Arc::new(Marks::of(reader.metadata().file_metadata()));
        let schema = described.root_schema();
        let names: Vec<String> = schema
            .get_fields()
            .iter()
            .map(|field| field.name().to_string())
            .collect();
        // The leaf column of each field that is a single value, and `None` for a
        // field that is a group, a list or a map.
        let leaves: Vec<Option<usize>> = (0..names.len())
            .map(|field| {
                let leaf = (0..described.num_columns()).find(|leaf| described.get_column_root_idx(*leaf) == field)?;
                (schema.get_fields()[field].is_primitive() && described.column(leaf).max_rep_level() == 0)
                    .then_some(leaf)
            })
            .collect();
        match &columns {
            Some(first) if *first != names => bail!("{input} has different columns from {}", source.inputs[0]),
            Some(_) => {}
            None => {
                stage.start(&Layout::named(&names))?;
                columns = Some(names);
            }
        }
        cursor.enter(input);
        let groups = reader.num_row_groups();
        let threads = source.threads().min(groups.saturating_sub(1));
        let skipped: Arc<Vec<bool>> = Arc::new(
            (0..groups)
                .map(|number| {
                    stage.skips(&Statistics {
                        group: reader.metadata().row_group(number),
                        leaves: &leaves,
                        marks: &marks,
                    })
                })
                .collect(),
        );
        let stopped = std::thread::scope(|scope| -> Result<bool> {
            let mut ahead: Option<Ahead> = None;
            for number in 0..groups {
                if skipped[number] {
                    cursor.skip(reader.metadata().row_group(number).num_rows());
                    if let Some(ahead) = &ahead {
                        ahead.passed(number);
                    }
                    continue;
                }
                let group = reader.get_row_group(number).map_err(failed)?;
                let rows = group.metadata().num_rows() as usize;
                let held = match &mut ahead {
                    Some(ahead) => match ahead.take(number) {
                        Decoded(_, _, Some(written)) => {
                            cursor.skip(rows as i64);
                            stage.write(written)?;
                            if stage.done() {
                                return Ok(true);
                            }
                            continue;
                        }
                        Decoded(held, Some(tally), _) => {
                            if stage.merge(&tally)? {
                                cursor.skip(rows as i64);
                                if stage.done() {
                                    return Ok(true);
                                }
                                continue;
                            }
                            held
                        }
                        Decoded(held, None, _) => held,
                    },
                    None => leaves.iter().map(|_| OnceCell::new()).collect(),
                };
                let load = |field: usize, rows: Option<&[u32]>| match leaves[field] {
                    Some(column) => leaf(group.as_ref(), column, rows, &marks),
                    None => nested(group.as_ref(), schema, field, rows),
                };
                let picked = RefCell::new(Vec::new());
                if run(&held, rows, &load, cursor, stage, input, &picked)? {
                    return Ok(true);
                }
                // The first row group read shows which columns the program reads,
                // and the rest are decoded on other threads before they are reached.
                if ahead.is_none() && threads > 1 && number + 1 < groups {
                    // A column that was picked is decoded whole, as other threads
                    // decode it at no cost to the program's.
                    let picked = picked.borrow();
                    let wanted: Vec<bool> = held
                        .iter()
                        .enumerate()
                        .map(|(field, cell)| cell.get().is_some() || picked.contains(&field))
                        .collect();
                    let plan = Plan {
                        first: number + 1,
                        groups,
                        skipped: skipped.clone(),
                        wanted,
                        partial: stage.partial(),
                        compiled: stage.compiled(),
                        layout: Layout::named(columns.clone().unwrap_or_default()),
                        marks: marks.clone(),
                    };
                    ahead = Some(Ahead::start(scope, path, threads, plan, &leaves));
                }
            }
            Ok(false)
        })?;
        if stopped {
            return stage.finish();
        }
    }
    stage.finish()
}

/// What a written column holds, worked out from all its values; see `Seen`. E.g. a
/// column of untyped `7` and `12` is `Int`, and one of `7` and `n/a` is `Untyped`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Bool,
    Int,
    Double,
    /// Decimals, of the largest scale any has and the most digits any has before the
    /// point. They are written as `DECIMAL(18, scale)` in 8 bytes when that takes 18
    /// digits or fewer, and otherwise as `DECIMAL(38, scale)` in 16; see `width()`.
    /// E.g. typed `1.5` and `2.25` are written as `1.50` and `2.25`.
    Decimal {
        scale: u32,
        whole: u32,
    },
    Date,
    Timestamp,
    /// Typed text, as `Value::Str` holds it.
    Text,
    /// Untyped text that is not all numbers of one kind that print back as it, e.g.
    /// `007` or `1e3`. It is written as it was, and `marks` name its column.
    Untyped,
    /// Values of more than one kind, or of a kind with no Parquet type here, such as an
    /// object or a duration. Each is written as `rows::encode()` writes it, and
    /// `marks` name its column.
    Encoded,
}

/// How a decimal column is held; see `Kind::Decimal`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Width {
    Narrow,
    Wide,
}

/// The digits of `magnitude`, where 0 has one.
fn digits(magnitude: u128) -> u32 {
    magnitude.checked_ilog10().map_or(1, |log| log + 1)
}

/// The digits before the point of the decimal `mantissa` at `scale`, where 0.5 has one.
fn whole(mantissa: u128, scale: u32) -> u32 {
    digits(mantissa).saturating_sub(scale).max(1)
}

/// The kinds of the values of a column so far, whether typed or untyped. A column of
/// both is `Kind::Encoded`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Seen {
    Nothing,
    Typed(Kind),
    Untyped(Kind),
}

impl Seen {
    fn add(self, value: &Value<'_>) -> Seen {
        match value {
            Value::Null => self,
            Value::Text(text) => {
                let this = match blocks::read(text) {
                    Some(Number::Int(_)) => Kind::Int,
                    Some(Number::Decimal(mantissa, scale)) => Kind::Decimal {
                        scale: u32::from(scale),
                        whole: whole(u128::from(mantissa.unsigned_abs()), u32::from(scale)),
                    },
                    None => Kind::Untyped,
                };
                match self {
                    Seen::Nothing => Seen::Untyped(this),
                    Seen::Untyped(kind) if kind == this => self,
                    // Untyped decimals of one scale print back as they were.
                    Seen::Untyped(Kind::Decimal { scale, whole: a }) => match this {
                        Kind::Decimal { scale: other, whole: b } if other == scale => {
                            Seen::Untyped(Kind::Decimal { scale, whole: a.max(b) })
                        }
                        _ => Seen::Untyped(Kind::Untyped),
                    },
                    Seen::Untyped(_) => Seen::Untyped(Kind::Untyped),
                    Seen::Typed(_) => Seen::Typed(Kind::Encoded),
                }
            }
            value => {
                let this = Kind::of(value);
                match self {
                    Seen::Nothing => Seen::Typed(this),
                    Seen::Typed(kind) => Seen::Typed(kind.join(this)),
                    Seen::Untyped(_) => Seen::Typed(Kind::Encoded),
                }
            }
        }
    }

    fn kind(self) -> Kind {
        match self {
            Seen::Nothing => Kind::Text,
            Seen::Typed(kind) | Seen::Untyped(kind) => match kind.width() {
                None => Kind::Encoded,
                Some(_) => kind,
            },
        }
    }
}

impl Kind {
    /// The kind of a typed value that is not null.
    fn of(value: &Value<'_>) -> Kind {
        match value {
            Value::Bool(_) => Kind::Bool,
            Value::Int(_) => Kind::Int,
            Value::Float(_) => Kind::Double,
            Value::Str(_) => Kind::Text,
            Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => Kind::Decimal {
                scale: u32::from(small.scale()),
                whole: whole(u128::from(small.mantissa().unsigned_abs()), u32::from(small.scale())),
            },
            Value::Scalar(Scalar::Decimal(Decimal::Big(big))) => {
                let (mantissa, scale) = big.as_bigint_and_exponent();
                match (u32::try_from(scale), u128::try_from(mantissa.magnitude())) {
                    (Ok(scale), Ok(mantissa)) => Kind::Decimal {
                        scale,
                        whole: whole(mantissa, scale),
                    },
                    _ => Kind::Encoded,
                }
            }
            Value::Scalar(Scalar::Date(_)) => Kind::Date,
            Value::Scalar(Scalar::Timestamp(_)) => Kind::Timestamp,
            _ => Kind::Encoded,
        }
    }

    /// The kind of a column of values of kinds `self` and `other`.
    fn join(self, other: Kind) -> Kind {
        match (self, other) {
            (a, b) if a == b => a,
            (Kind::Decimal { scale: a, whole: c }, Kind::Decimal { scale: b, whole: d }) => Kind::Decimal {
                scale: a.max(b),
                whole: c.max(d),
            },
            _ => Kind::Encoded,
        }
    }

    /// How a decimal column is held, or `None` if its values need more than 38
    /// digits. Other kinds are `Narrow`.
    fn width(self) -> Option<Width> {
        match self {
            Kind::Decimal { scale, whole } if scale + whole <= 18 => Some(Width::Narrow),
            Kind::Decimal { scale, whole } if scale + whole <= 38 => Some(Width::Wide),
            Kind::Decimal { .. } => None,
            _ => Some(Width::Narrow),
        }
    }

    fn column(self, name: &str) -> Result<Type> {
        let (physical, logical, length) = match self {
            Kind::Bool => (Physical::BOOLEAN, None, None),
            Kind::Int => (Physical::INT64, None, None),
            Kind::Double => (Physical::DOUBLE, None, None),
            Kind::Decimal { scale, .. } => match self.width() {
                Some(Width::Narrow) => (Physical::INT64, Some(LogicalType::decimal(scale as i32, 18)), None),
                _ => (
                    Physical::FIXED_LEN_BYTE_ARRAY,
                    Some(LogicalType::decimal(scale as i32, 38)),
                    Some(16),
                ),
            },
            Kind::Date => (Physical::INT32, Some(LogicalType::Date), None),
            Kind::Timestamp => (
                Physical::INT64,
                Some(LogicalType::timestamp(true, TimeUnit::MICROS)),
                None,
            ),
            Kind::Text | Kind::Untyped => (Physical::BYTE_ARRAY, Some(LogicalType::String), None),
            Kind::Encoded => (Physical::BYTE_ARRAY, None, None),
        };
        let mut column = Type::primitive_type_builder(name, physical)
            .with_repetition(Repetition::OPTIONAL)
            .with_logical_type(logical);
        if let Kind::Decimal { scale, .. } = self {
            let precision = if self.width() == Some(Width::Narrow) { 18 } else { 38 };
            column = column.with_precision(precision).with_scale(scale as i32);
        }
        if let Some(length) = length {
            column = column.with_length(length);
        }
        Ok(column.build()?)
    }
}

/// The rows of a row group. A Parquet file has fewer, larger groups than this in most
/// writers. The size here bounds the rows decoded at once.
const BATCH: usize = 65_536;

/// Bytes that the Parquet writer has written and `ParquetSink` has not yet passed on.
/// The writer needs a destination it can send to another thread, which an output is
/// not.
#[derive(Clone, Default)]
struct Pending(Arc<Mutex<Vec<u8>>>);

impl Pending {
    /// Writes the bytes held to `output`.
    fn pass_on(&self, output: &mut dyn Write) -> Result<()> {
        let bytes = std::mem::take(&mut *self.0.lock().expect("no writer panics"));
        output.write_all(&bytes)?;
        Ok(())
    }
}

impl Write for Pending {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("no writer panics").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Writes the rows pushed into it as a Parquet file, compressed with zstd, once they
/// have all come. Every column may hold nulls, and holds each value as it came: see
/// `Kind`. A program reading the file back sees what it saw before it was written.
///
/// NOTE: the rows are held as `Blocks`, which go to files past `--memory`, as a
/// column's kind is known only from all of its values.
pub struct ParquetSink {
    output: Box<dyn Write>,
    names: Option<Vec<String>>,
    rows: Blocks,
}

impl ParquetSink {
    pub fn new(output: Box<dyn Write>) -> Self {
        ParquetSink {
            output,
            names: None,
            rows: Blocks::default(),
        }
    }

    /// Calls `f` with the place of each of `count` rows from `start`, and then with the
    /// name and value of each of its fields. A row of `Line::names()` or one that
    /// names its own fields has their names, and any other has its 1-based positions.
    fn fields(&self, start: usize, count: usize, f: &mut dyn FnMut(Visit<'_>)) {
        let mut positions: Vec<String> = Vec::new();
        let mut row = start;
        self.rows.visit(start, count, &mut |record| {
            f(Visit::Row(row));
            row += 1;
            match &self.names {
                Some(names) => {
                    for (position, name) in names.iter().enumerate() {
                        f(Visit::Value(position, name, record.get(position)));
                    }
                }
                None if record.named() => {
                    for position in 0..record.len() {
                        f(Visit::Value(
                            position,
                            record.name(position).unwrap_or_default(),
                            record.get(position),
                        ));
                    }
                }
                None => {
                    while positions.len() < record.len() {
                        positions.push((positions.len() + 1).to_string());
                    }
                    for (position, name) in positions.iter().enumerate().take(record.len()) {
                        f(Visit::Value(position, name, record.get(position)));
                    }
                }
            }
        });
    }

    /// The name and kind of each column, in the order the names first come.
    fn columns(&self) -> Vec<(String, Kind)> {
        let mut columns: Vec<(String, Seen)> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();
        self.fields(0, self.rows.len(), &mut |field| {
            let Visit::Value(position, name, value) = field else {
                return;
            };
            // Rows of one shape have each field at the place of its position.
            let place = match columns.get(position) {
                Some((column, _)) if column == name => position,
                _ => *places.entry(name.to_string()).or_insert_with(|| {
                    columns.push((name.to_string(), Seen::Nothing));
                    columns.len() - 1
                }),
            };
            columns[place].1 = columns[place].1.add(&value);
        });
        columns.into_iter().map(|(name, seen)| (name, seen.kind())).collect()
    }
}

/// What `ParquetSink::fields()` gives: the start of a row, by its place, or one of its
/// fields, by its position in the row, name and value.
enum Visit<'a> {
    Row(usize),
    Value(usize, &'a str, Value<'a>),
}

/// Writes `held`, the values of the rows of a row group that are not null, to
/// `column` as `kind` says. `present` says which rows have a value. Encoded values
/// add the labels of their enums to `labels`.
fn write_column(
    column: &mut parquet::file::writer::SerializedColumnWriter<'_>,
    kind: Kind,
    held: &[Value<'static>],
    present: &[i16],
    labels: &mut Labels,
) -> Result<()> {
    let present = Some(present);
    // A value the kind does not take is a fault in `Seen`, which saw every value.
    let unfit = |value: &Value| anyhow!("a {kind:?} column of a Parquet file cannot take \"{}\"", value.text());
    match kind {
        Kind::Bool => {
            let values = held.iter().map(|value| match value {
                Value::Bool(value) => Ok(*value),
                other => Err(unfit(other)),
            });
            column
                .typed::<BoolType>()
                .write_batch(&values.collect::<Result<Vec<_>>>()?, present, None)?;
        }
        Kind::Int => {
            let values = held.iter().map(|value| match value {
                Value::Int(value) => Ok(*value),
                Value::Text(text) => match blocks::read(text) {
                    Some(Number::Int(value)) => Ok(value),
                    _ => Err(unfit(value)),
                },
                other => Err(unfit(other)),
            });
            column
                .typed::<Int64Type>()
                .write_batch(&values.collect::<Result<Vec<_>>>()?, present, None)?;
        }
        Kind::Double => {
            let values = held.iter().map(|value| match value {
                Value::Float(value) => Ok(*value),
                other => Err(unfit(other)),
            });
            column
                .typed::<DoubleType>()
                .write_batch(&values.collect::<Result<Vec<_>>>()?, present, None)?;
        }
        Kind::Decimal { scale, .. } => {
            // The mantissa at the column's scale of `mantissa` at `from`.
            let scaled = |mantissa: i64, from: u8, value: &Value| {
                10i128
                    .checked_pow(scale - u32::from(from))
                    .and_then(|by| i128::from(mantissa).checked_mul(by))
                    .ok_or_else(|| unfit(value))
            };
            let mantissas = held.iter().map(|value| match value {
                Value::Text(text) => match blocks::read(text) {
                    Some(Number::Decimal(mantissa, from)) => scaled(mantissa, from, value),
                    _ => Err(unfit(value)),
                },
                Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => scaled(small.mantissa(), small.scale(), value),
                Value::Scalar(Scalar::Decimal(Decimal::Big(big))) => {
                    let (digits, _) = big.with_scale(i64::from(scale)).into_bigint_and_exponent();
                    i128::try_from(digits).map_err(|_| unfit(value))
                }
                other => Err(unfit(other)),
            });
            let mantissas = mantissas.collect::<Result<Vec<_>>>()?;
            match kind.width() {
                Some(Width::Narrow) => {
                    let narrow: Vec<i64> = mantissas.iter().map(|mantissa| *mantissa as i64).collect();
                    column.typed::<Int64Type>().write_batch(&narrow, present, None)?;
                }
                _ => {
                    let wide: Vec<FixedLenByteArray> = mantissas
                        .iter()
                        .map(|mantissa| FixedLenByteArray::from(ByteArray::from(mantissa.to_be_bytes().to_vec())))
                        .collect();
                    column
                        .typed::<FixedLenByteArrayType>()
                        .write_batch(&wide, present, None)?;
                }
            }
        }
        Kind::Date => {
            let values = held.iter().map(|value| match value {
                Value::Scalar(Scalar::Date(date)) => Ok(date
                    .since((jiff::Unit::Day, epoch()))
                    .map_err(|_| unfit(value))?
                    .get_days()),
                other => Err(unfit(other)),
            });
            column
                .typed::<Int32Type>()
                .write_batch(&values.collect::<Result<Vec<_>>>()?, present, None)?;
        }
        Kind::Timestamp => {
            let values = held.iter().map(|value| match value {
                Value::Scalar(Scalar::Timestamp(moment)) => Ok(moment.as_microsecond()),
                other => Err(unfit(other)),
            });
            column
                .typed::<Int64Type>()
                .write_batch(&values.collect::<Result<Vec<_>>>()?, present, None)?;
        }
        Kind::Text | Kind::Untyped => {
            let values: Vec<ByteArray> = held
                .iter()
                .map(|value| ByteArray::from(value.text().into_owned().into_bytes()))
                .collect();
            column.typed::<ByteArrayType>().write_batch(&values, present, None)?;
        }
        Kind::Encoded => {
            let values: Vec<ByteArray> = held
                .iter()
                .map(|value| {
                    let mut bytes = Vec::new();
                    crate::rows::encode(value, &mut bytes, labels, None);
                    ByteArray::from(bytes)
                })
                .collect();
            column.typed::<ByteArrayType>().write_batch(&values, present, None)?;
        }
    }
    Ok(())
}

impl Stage for ParquetSink {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.rows.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.rows.finish()?;
        let columns = self.columns();
        let fields = columns
            .iter()
            .map(|(name, kind)| kind.column(name).map(Arc::new))
            .collect::<Result<Vec<_>>>()?;
        let schema = Type::group_type_builder("schema").with_fields(fields).build()?;
        let properties = WriterProperties::builder()
            .set_compression(Compression::ZSTD(Default::default()))
            .build();
        let pending = Pending::default();
        let mut writer = SerializedFileWriter::new(pending.clone(), Arc::new(schema), Arc::new(properties))?;
        let places: HashMap<&str, usize> = columns
            .iter()
            .enumerate()
            .map(|(place, (name, _))| (name.as_str(), place))
            .collect();
        let mut labels = Labels::default();
        let total = self.rows.len();
        // A file of no rows has one row group.
        for number in 0..total.div_ceil(BATCH).max(1) {
            let start = number * BATCH;
            let count = BATCH.min(total - start);
            // The values of each column that are not null, and whether each row has one.
            let mut held: Vec<Vec<Value<'static>>> = vec![Vec::new(); columns.len()];
            let mut present: Vec<Vec<i16>> = vec![vec![0; count]; columns.len()];
            let mut row = 0;
            self.fields(start, count, &mut |field| match field {
                Visit::Row(place) => row = place - start,
                Visit::Value(position, name, value) => {
                    let place = match columns.get(position) {
                        Some((column, _)) if column == name => position,
                        _ => places[name],
                    };
                    // A name given twice in a row keeps its first value.
                    if value != Value::Null && present[place][row] == 0 {
                        present[place][row] = 1;
                        held[place].push(value.owned());
                    }
                }
            });
            let mut group = writer.next_row_group()?;
            for (place, (_, kind)) in columns.iter().enumerate() {
                let Some(mut column) = group.next_column()? else {
                    bail!("the Parquet writer has fewer columns than were declared");
                };
                write_column(&mut column, *kind, &held[place], &present[place], &mut labels)?;
                column.close()?;
            }
            group.close()?;
            pending.pass_on(&mut self.output)?;
        }
        let named = |wanted: Kind| -> Vec<&str> {
            columns
                .iter()
                .filter(|(_, kind)| *kind == wanted)
                .map(|(name, _)| name.as_str())
                .collect()
        };
        let marks = serde_json::json!({
            "version": MARKS_VERSION,
            "untyped": named(Kind::Untyped),
            "encoded": named(Kind::Encoded),
            "labels": labels.lists().collect::<Vec<_>>(),
        });
        writer.append_key_value_metadata(KeyValue::new("hawk".to_string(), marks.to_string()));
        writer.close()?;
        pending.pass_on(&mut self.output)?;
        Ok(self.output.flush()?)
    }
}

#[cfg(test)]
mod tests {
    use super::paged::hybrid;

    /// The hybrid encoding as the Parquet format has it: a run is a header of its length
    /// shifted left once, then its value in as many bytes as the width takes; a group of
    /// eight packed values is a header of the groups shifted left once and set to 1, then
    /// the values from the lowest bit.
    #[test]
    fn reads_runs_and_packed_groups() {
        // A run of 5 threes at width 2, then one group of 0..8 at width 3.
        let data = [10, 3, 3, 0b1000_1000, 0b1100_0110, 0b1111_1010];
        assert_eq!(hybrid(&data, 2, 5), Some(vec![3; 5]));
        let both = [&[10u8, 3][..], &[3, 0b1000_1000, 0b1100_0110, 0b1111_1010]].concat();
        assert_eq!(hybrid(&both, 3, 13), Some(vec![3, 3, 3, 3, 3, 0, 1, 2, 3, 4, 5, 6, 7]));
        // A packed group holds eight values, of which only those asked for are taken.
        assert_eq!(
            hybrid(&[3, 0b1000_1000, 0b1100_0110, 0b1111_1010], 3, 3),
            Some(vec![0, 1, 2])
        );
        // A width of 0 is all zeros, and data that ends too soon is refused.
        assert_eq!(hybrid(&[8], 0, 4), Some(vec![0; 4]));
        assert_eq!(hybrid(&[3, 1], 3, 8), None);
    }

    /// Values packed and in runs, at every width either side of a byte, come back as
    /// they went in, and levels of 1 bit come back as `Bits` too.
    #[test]
    fn reads_every_width() {
        // A run of `run` copies of `value`, then the values of `packed` in groups.
        fn encoded(value: u32, run: usize, packed: &[u32], width: usize) -> Vec<u8> {
            let mut data = vec![(run << 1) as u8];
            data.extend(&value.to_le_bytes()[..width.div_ceil(8)]);
            let groups = packed.len().div_ceil(8);
            data.push(((groups << 1) | 1) as u8);
            let mut bytes = vec![0u8; groups * width];
            for (place, value) in packed.iter().enumerate() {
                for bit in 0..width {
                    if value >> bit & 1 == 1 {
                        let at = place * width + bit;
                        bytes[at / 8] |= 1 << (at % 8);
                    }
                }
            }
            data.extend(bytes);
            data
        }
        for width in 1..=20usize {
            let mask = (1u64 << width) - 1;
            let packed: Vec<u32> = (0..61u64).map(|n| ((n * 2_654_435_761) & mask) as u32).collect();
            let data = encoded(mask as u32, 5, &packed, width);
            let expected: Vec<u32> = std::iter::repeat_n(mask as u32, 5)
                .chain(packed.iter().copied())
                .collect();
            assert_eq!(hybrid(&data, width as u8, 66), Some(expected.clone()), "width {width}");
            assert_eq!(
                hybrid(&data, width as u8, 60),
                Some(expected[..60].to_vec()),
                "width {width}"
            );
            if width == 1 {
                for count in [3, 5, 6, 66] {
                    let mut levels = crate::bits::Bits::zeros(2);
                    let ones = super::paged::flags(&data, count, &mut levels);
                    let flags = &expected[..count];
                    let mut wanted = crate::bits::Bits::zeros(2);
                    wanted.extend(&crate::bits::Bits::of(count, |row| flags[row] == 1));
                    assert_eq!(levels, wanted, "{count}");
                    assert_eq!(ones, Some(flags.iter().filter(|flag| **flag == 1).count()));
                }
            }
        }
    }
}

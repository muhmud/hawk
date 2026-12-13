//! Reads and writes Parquet files.
//!
//! kind        what a written column holds, which decides its Parquet type; see `Kind`
//! batch       the rows of one row group. The first batch decides the kind of every
//!             column, as a Parquet file states its columns before its rows.
//!
//! Reading gives every column its own type: a decimal is a decimal, a date a date,
//! and a timestamp a timestamp. A group is an object, and a list or a map is a list
//! or an object.
//!
//! NOTE: a file is read from a path and not from standard input, as its footer is
//! read first.

use std::borrow::Cow;
use std::fs::File;
use std::io::Write;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use bigdecimal::num_bigint::BigInt;
use bigdecimal::BigDecimal;
use parquet::basic::{Compression, LogicalType, Repetition, TimeUnit, Type as Physical};
use parquet::data_type::{
    BoolType, ByteArray, ByteArrayType, DoubleType, FixedLenByteArray, FixedLenByteArrayType, Int32Type, Int64Type,
};
use parquet::file::properties::WriterProperties;
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::file::writer::SerializedFileWriter;
use parquet::record::Field;
use parquet::schema::types::Type;

use crate::format::{Cursor, Source};
use crate::io::Input;
use crate::json::{self, Line};
use crate::record::{Layout, Record};
use crate::scalar::Scalar;
use crate::stage::Stage;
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
        Field::Decimal(decimal) => Value::Scalar(Scalar::Decimal(BigDecimal::new(
            BigInt::from_signed_bytes_be(decimal.data()),
            i64::from(decimal.scale()),
        ))),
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

/// Pushes every row of every input of `source` into `stage`. The inputs must have the
/// same columns.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    let mut columns: Option<Vec<String>> = None;
    for input in &source.inputs {
        let Input::File(path) = input else {
            bail!("a Parquet file is read from a file, not from {input}");
        };
        let file = File::open(path).with_context(|| format!("cannot open {input}"))?;
        let reader = SerializedFileReader::new(file).map_err(|error| anyhow!("cannot read {input}: {error}"))?;
        let schema = reader.metadata().file_metadata().schema();
        let names: Vec<String> = schema
            .get_fields()
            .iter()
            .map(|field| field.name().to_string())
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
        let rows = reader
            .get_row_iter(None)
            .map_err(|error| anyhow!("cannot read {input}: {error}"))?;
        for row in rows {
            let row = row.map_err(|error| anyhow!("cannot read {input}: {error}"))?;
            cursor.advance();
            stage.push(&row.get_column_iter().map(|(_, field)| value(field)).collect::<Vec<_>>())?;
            if stage.done() {
                return stage.finish();
            }
        }
    }
    stage.finish()
}

/// What a written column holds. E.g. a column of `1`, `2.5` and null is `Double`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Bool,
    Int,
    /// A column with a float in it, and otherwise only numbers.
    Double,
    /// A column with a decimal in it, and otherwise only whole numbers, with the most
    /// digits after the point that any of them has. It is written as `DECIMAL(38, n)`.
    Decimal(u32),
    Date,
    Timestamp,
    /// Anything else, as its text. A list or an object is its JSON.
    Text,
}

impl Kind {
    /// The kind of a column that holds `values`. Nulls do not count.
    fn of<'a>(values: impl Iterator<Item = &'a Value<'static>>) -> Kind {
        let mut kind: Option<Kind> = None;
        for value in values {
            let this = match value {
                Value::Null => continue,
                Value::Bool(_) => Kind::Bool,
                Value::Int(_) => Kind::Int,
                Value::Float(_) => Kind::Double,
                Value::Scalar(Scalar::Decimal(decimal)) => {
                    Kind::Decimal(decimal.fractional_digit_count().max(0) as u32)
                }
                Value::Scalar(Scalar::Date(_)) => Kind::Date,
                Value::Scalar(Scalar::Timestamp(_)) => Kind::Timestamp,
                _ => Kind::Text,
            };
            kind = Some(match (kind, this) {
                (None, this) => this,
                (Some(kind), this) if kind == this => kind,
                (Some(Kind::Decimal(a)), Kind::Decimal(b)) => Kind::Decimal(a.max(b)),
                (Some(Kind::Int), Kind::Decimal(scale)) | (Some(Kind::Decimal(scale)), Kind::Int) => {
                    Kind::Decimal(scale)
                }
                (Some(Kind::Int | Kind::Double | Kind::Decimal(_)), Kind::Int | Kind::Double | Kind::Decimal(_)) => {
                    Kind::Double
                }
                _ => Kind::Text,
            });
        }
        kind.unwrap_or(Kind::Text)
    }

    fn name(self) -> &'static str {
        match self {
            Kind::Bool => "true and false",
            Kind::Int => "whole numbers",
            Kind::Double => "numbers",
            Kind::Decimal(_) => "decimals",
            Kind::Date => "dates",
            Kind::Timestamp => "timestamps",
            Kind::Text => "text",
        }
    }

    fn column(self, name: &str) -> Result<Type> {
        let (physical, logical, length) = match self {
            Kind::Bool => (Physical::BOOLEAN, None, None),
            Kind::Int => (Physical::INT64, None, None),
            Kind::Double => (Physical::DOUBLE, None, None),
            Kind::Decimal(scale) => (
                Physical::FIXED_LEN_BYTE_ARRAY,
                Some(LogicalType::decimal(scale as i32, 38)),
                Some(16),
            ),
            Kind::Date => (Physical::INT32, Some(LogicalType::Date), None),
            Kind::Timestamp => (
                Physical::INT64,
                Some(LogicalType::timestamp(true, TimeUnit::MICROS)),
                None,
            ),
            Kind::Text => (Physical::BYTE_ARRAY, Some(LogicalType::String), None),
        };
        let mut column = Type::primitive_type_builder(name, physical)
            .with_repetition(Repetition::OPTIONAL)
            .with_logical_type(logical);
        if let Kind::Decimal(scale) = self {
            column = column.with_precision(38).with_scale(scale as i32);
        }
        if let Some(length) = length {
            column = column.with_length(length);
        }
        Ok(column.build()?)
    }
}

/// The rows of a row group. A Parquet file has fewer, larger groups than this in most
/// writers. The size here bounds the rows held in memory.
const BATCH: usize = 65_536;

/// Bytes that the Parquet writer has written and `ParquetSink` has not yet passed on.
/// The writer needs a destination it can send to another thread, which an output is
/// not.
#[derive(Clone, Default)]
struct Pending(Arc<Mutex<Vec<u8>>>);

impl Write for Pending {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("no writer panics").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Writes the rows pushed into it as a Parquet file, compressed with zstd. Every
/// column may hold nulls.
///
/// NOTE: the first `BATCH` rows decide the columns and the kind of each. A later row
/// with another column, or a value its column cannot hold, is an error. E.g. a column
/// of whole numbers for 65,536 rows and then `"n/a"` fails, and a `cast` to text
/// before writing avoids it.
pub struct ParquetSink {
    output: Box<dyn Write>,
    pending: Pending,
    names: Option<Vec<String>>,
    rows: Vec<Vec<(String, Value<'static>)>>,
    /// The columns, once the first batch has decided them.
    columns: Vec<(String, Kind)>,
    writer: Option<SerializedFileWriter<Pending>>,
    written: usize,
}

impl ParquetSink {
    pub fn new(output: Box<dyn Write>) -> Self {
        ParquetSink {
            output,
            pending: Pending::default(),
            names: None,
            rows: Vec::new(),
            columns: Vec::new(),
            writer: None,
            written: 0,
        }
    }

    /// Writes the rows held as a row group, after opening the file if this is the first.
    fn batch(&mut self) -> Result<()> {
        if self.writer.is_none() {
            for (name, _) in self.rows.iter().flatten() {
                if !self.columns.iter().any(|(column, _)| column == name) {
                    self.columns.push((name.clone(), Kind::Text));
                }
            }
            for (name, kind) in &mut self.columns {
                let values = self
                    .rows
                    .iter()
                    .flatten()
                    .filter(|(key, _)| key == name)
                    .map(|(_, value)| value);
                *kind = Kind::of(values);
            }
            let fields = self
                .columns
                .iter()
                .map(|(name, kind)| kind.column(name).map(Arc::new))
                .collect::<Result<Vec<_>>>()?;
            let schema = Type::group_type_builder("schema").with_fields(fields).build()?;
            let properties = WriterProperties::builder()
                .set_compression(Compression::ZSTD(Default::default()))
                .build();
            self.writer = Some(SerializedFileWriter::new(
                self.pending.clone(),
                Arc::new(schema),
                Arc::new(properties),
            )?);
        }
        let rows = std::mem::take(&mut self.rows);
        let first = self.written;
        self.written += rows.len();
        let writer = self.writer.as_mut().expect("opened above");
        let mut group = writer.next_row_group()?;
        for (name, kind) in &self.columns {
            let Some(mut column) = group.next_column()? else {
                bail!("the Parquet writer has fewer columns than were declared");
            };
            // A value for every row that has one, and for every row whether it has one.
            let mut present = Vec::with_capacity(rows.len());
            let mut held: Vec<&Value<'static>> = Vec::new();
            for (place, row) in rows.iter().enumerate() {
                if let Some((other, _)) = row
                    .iter()
                    .find(|(key, _)| !self.columns.iter().any(|(name, _)| name == key))
                {
                    bail!(
                        "row {} has a column \"{other}\" that the first {BATCH} rows do not, and a Parquet file states its columns before its rows",
                        first + place + 1
                    );
                }
                match row.iter().find(|(key, _)| key == name) {
                    Some((_, value)) if *value != Value::Null => {
                        present.push(1i16);
                        held.push(value);
                    }
                    _ => present.push(0i16),
                }
            }
            let unfit = |value: &Value| {
                anyhow!(
                    "column \"{name}\" holds {} in the first {BATCH} rows, and then \"{}\"; cast it to one type before it is written",
                    kind.name(),
                    value.text()
                )
            };
            let number = |value: &Value| match value {
                Value::Int(value) => Some(*value as f64),
                Value::Float(value) => Some(*value),
                Value::Scalar(Scalar::Decimal(decimal)) => decimal.to_string().parse().ok(),
                _ => None,
            };
            match kind {
                Kind::Bool => {
                    let values = held.iter().map(|value| match value {
                        Value::Bool(value) => Ok(*value),
                        other => Err(unfit(other)),
                    });
                    column.typed::<BoolType>().write_batch(
                        &values.collect::<Result<Vec<_>>>()?,
                        Some(&present),
                        None,
                    )?;
                }
                Kind::Int => {
                    let values = held.iter().map(|value| match value {
                        Value::Int(value) => Ok(*value),
                        other => Err(unfit(other)),
                    });
                    column.typed::<Int64Type>().write_batch(
                        &values.collect::<Result<Vec<_>>>()?,
                        Some(&present),
                        None,
                    )?;
                }
                Kind::Double => {
                    let values = held.iter().map(|value| number(value).ok_or_else(|| unfit(value)));
                    column.typed::<DoubleType>().write_batch(
                        &values.collect::<Result<Vec<_>>>()?,
                        Some(&present),
                        None,
                    )?;
                }
                Kind::Decimal(scale) => {
                    let values = held.iter().map(|value| {
                        let decimal = match value {
                            Value::Int(value) => BigDecimal::from(*value),
                            Value::Scalar(Scalar::Decimal(decimal)) => decimal.clone(),
                            other => return Err(unfit(other)),
                        };
                        if decimal.fractional_digit_count() > i64::from(*scale) {
                            return Err(unfit(value));
                        }
                        let (digits, _) = decimal.with_scale(i64::from(*scale)).into_bigint_and_exponent();
                        let digits = i128::try_from(digits).map_err(|_| unfit(value))?;
                        Ok(FixedLenByteArray::from(ByteArray::from(digits.to_be_bytes().to_vec())))
                    });
                    column.typed::<FixedLenByteArrayType>().write_batch(
                        &values.collect::<Result<Vec<_>>>()?,
                        Some(&present),
                        None,
                    )?;
                }
                Kind::Date => {
                    let values = held.iter().map(|value| match value {
                        Value::Scalar(Scalar::Date(date)) => Ok(date
                            .since((jiff::Unit::Day, epoch()))
                            .map_err(|_| unfit(value))?
                            .get_days()),
                        other => Err(unfit(other)),
                    });
                    column.typed::<Int32Type>().write_batch(
                        &values.collect::<Result<Vec<_>>>()?,
                        Some(&present),
                        None,
                    )?;
                }
                Kind::Timestamp => {
                    let values = held.iter().map(|value| match value {
                        Value::Scalar(Scalar::Timestamp(moment)) => Ok(moment.as_microsecond()),
                        other => Err(unfit(other)),
                    });
                    column.typed::<Int64Type>().write_batch(
                        &values.collect::<Result<Vec<_>>>()?,
                        Some(&present),
                        None,
                    )?;
                }
                Kind::Text => {
                    let values: Vec<ByteArray> = held
                        .iter()
                        .map(|value| match value {
                            Value::Array(_) | Value::Object(_) => ByteArray::from(json::text(value).into_bytes()),
                            value => ByteArray::from(value.text().into_owned().into_bytes()),
                        })
                        .collect();
                    column
                        .typed::<ByteArrayType>()
                        .write_batch(&values, Some(&present), None)?;
                }
            }
            column.close()?;
        }
        group.close()?;
        self.pass_on()
    }

    fn pass_on(&mut self) -> Result<()> {
        let bytes = std::mem::take(&mut *self.pending.0.lock().expect("no writer panics"));
        self.output.write_all(&bytes)?;
        Ok(())
    }
}

impl Stage for ParquetSink {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.names = Line::names(layout);
        if let Some(names) = &self.names {
            self.columns = names.iter().map(|name| (name.clone(), Kind::Text)).collect();
        }
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Line {
            names: self.names.as_deref(),
            record,
        };
        let fields = match row.value() {
            Value::Object(fields) => fields.into_owned(),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(place, item)| ((place + 1).to_string(), item.clone()))
                .collect(),
            _ => Vec::new(),
        };
        self.rows
            .push(fields.into_iter().map(|(name, value)| (name, value.infer())).collect());
        if self.rows.len() == BATCH {
            self.batch()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if !self.rows.is_empty() || self.writer.is_none() {
            self.batch()?;
        }
        if let Some(writer) = self.writer.take() {
            writer.close()?;
        }
        self.pass_on()?;
        Ok(self.output.flush()?)
    }
}

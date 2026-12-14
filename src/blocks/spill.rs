//! Blocks written to Parquet files when the blocks held in memory would pass the
//! budget. A replay reads back only the columns that its stages ask for.
//!
//! Glossary:
//!   budget     the bytes that blocks of columns may take in memory, for all snapshots
//!              of the run together; see `set_budget()`
//!   resident   the bytes that blocks of columns held in memory take now
//!   spilled    a block whose values are in a file. Its shape, encodings, labels and
//!              summary stay in memory, so that a replay can skip it unread
//!
//! A spilled block is one row group of a file of its own, in a directory for the
//! process under the directory `set_directory()` gave. Column `cN` holds the
//! dense values of column N of the block, and a null where its row is null. Column
//! `line` holds the line of each row, when rows have one.
//!
//! NOTE: the file is removed when its block is dropped. A run that is killed leaves its
//! directory behind.

use std::cell::{Cell, OnceCell, RefCell};
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use parquet::basic::{Compression, Repetition, Type as Physical};
use parquet::column::reader::{ColumnReader, ColumnReaderImpl};
use parquet::data_type::{BoolType, ByteArray, ByteArrayType, DataType, DoubleType, Int64Type};
use parquet::file::properties::WriterProperties;
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::types::Type;

use super::{Column, Columns, Shape, Texts, Typing, Values, Words, NONE};
use crate::bits::Bits;
use crate::scalar::Labels;
use crate::stage::{Known, Summary};

thread_local! {
    static BUDGET: Cell<usize> = const { Cell::new(usize::MAX) };
    static RESIDENT: Cell<usize> = const { Cell::new(0) };
    /// The number of the next file.
    static NEXT: Cell<u64> = const { Cell::new(0) };
    static DIRECTORY: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Sets the directory that spilled blocks are written under, which is `--temp-dir`.
pub fn set_directory(directory: PathBuf) {
    DIRECTORY.set(Some(directory));
}

/// Sets the budget for the rest of the run.
pub fn set_budget(bytes: usize) {
    BUDGET.set(bytes);
}

/// Counts `bytes` as resident, if they fit in the budget, and gives whether they did.
pub(super) fn reserve(bytes: usize) -> bool {
    let resident = RESIDENT.get();
    let fits = resident.saturating_add(bytes) <= BUDGET.get();
    if fits {
        RESIDENT.set(resident + bytes);
    }
    fits
}

/// Stops counting `bytes` that `reserve()` counted.
pub(super) fn release(bytes: usize) {
    RESIDENT.set(RESIDENT.get() - bytes);
}

/// How a column of a spilled block held its values, which its file does not say.
#[derive(Clone, Copy)]
pub(super) enum Kept {
    Empty,
    Int(Typing),
    Float,
    Decimal(u8, Typing),
    Bool,
    Coded(Typing),
    Plain(Typing),
    Encoded,
}

/// A block whose values are in a file.
pub struct Spilled {
    path: PathBuf,
    shape: Shape,
    rows: usize,
    kept: Vec<Kept>,
    known: Vec<Option<Known>>,
    labels: Labels,
}

impl Spilled {
    pub(super) fn shape(&self) -> &Shape {
        &self.shape
    }

    /// Writes `columns` to a file of its own.
    pub(super) fn write(mut columns: Columns) -> Result<Spilled> {
        let directory = DIRECTORY
            .with_borrow(Clone::clone)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("hawk-{}", std::process::id()));
        std::fs::create_dir_all(&directory)
            .with_context(|| format!("cannot make {} for a snapshot past --memory", directory.display()))?;
        let number = NEXT.get();
        NEXT.set(number + 1);
        let path = directory.join(format!("block-{number}.parquet"));
        let file = File::create(&path).with_context(|| format!("cannot write {}", path.display()))?;
        let held: Vec<&Column> = columns
            .columns
            .iter()
            .map(|column| column.get().expect("a block in memory holds every column"))
            .collect();
        let lines = columns.lines.get().filter(|lines| lines.len() > 0);
        let fields = held
            .iter()
            .enumerate()
            .map(|(position, column)| field(&format!("c{position}"), physical(&column.values), Repetition::OPTIONAL))
            .chain(lines.map(|_| field("line", Physical::BYTE_ARRAY, Repetition::REQUIRED)))
            .collect::<Result<Vec<_>>>()?;
        let schema = Type::group_type_builder("block").with_fields(fields).build()?;
        let properties = WriterProperties::builder()
            .set_compression(Compression::UNCOMPRESSED)
            .build();
        let mut writer = SerializedFileWriter::new(file, Arc::new(schema), Arc::new(properties))?;
        let mut group = writer.next_row_group()?;
        for column in &held {
            let Some(mut writer) = group.next_column()? else {
                bail!("the Parquet writer has fewer columns than were declared");
            };
            let present: Vec<i16> = match &column.places {
                None => vec![1; columns.rows],
                Some(places) => places.iter().map(|place| i16::from(*place != NONE)).collect(),
            };
            let levels = Some(&present[..]);
            match &column.values {
                Values::Empty => {
                    writer.typed::<Int64Type>().write_batch(&[], levels, None)?;
                }
                Values::Int(values, _) | Values::Decimal(values, _, _) => {
                    writer.typed::<Int64Type>().write_batch(values, levels, None)?;
                }
                Values::Float(values) => {
                    writer.typed::<DoubleType>().write_batch(values, levels, None)?;
                }
                Values::Bool(values) => {
                    writer.typed::<BoolType>().write_batch(values, levels, None)?;
                }
                Values::Coded { words, codes, .. } => {
                    let words: Vec<ByteArray> = words.iter().map(|word| ByteArray::from(word.as_str())).collect();
                    let values: Vec<ByteArray> = codes.iter().map(|code| words[*code as usize].clone()).collect();
                    writer.typed::<ByteArrayType>().write_batch(&values, levels, None)?;
                }
                Values::Plain(texts, _) => {
                    let values: Vec<ByteArray> = (0..texts.len())
                        .map(|place| ByteArray::from(texts.get(place)))
                        .collect();
                    writer.typed::<ByteArrayType>().write_batch(&values, levels, None)?;
                }
                Values::Encoded(bytes, ends) => {
                    let values: Vec<ByteArray> = (0..ends.len())
                        .map(|place| {
                            let start = if place == 0 { 0 } else { ends[place - 1] as usize };
                            ByteArray::from(bytes[start..ends[place] as usize].to_vec())
                        })
                        .collect();
                    writer.typed::<ByteArrayType>().write_batch(&values, levels, None)?;
                }
            }
            writer.close()?;
        }
        if let Some(lines) = lines {
            let Some(mut writer) = group.next_column()? else {
                bail!("the Parquet writer has fewer columns than were declared");
            };
            let lines: Vec<ByteArray> = (0..lines.len()).map(|row| ByteArray::from(lines.get(row))).collect();
            writer.typed::<ByteArrayType>().write_batch(&lines, None, None)?;
            writer.close()?;
        }
        group.close()?;
        writer.close()?;
        let known = (0..columns.columns.len())
            .map(|position| Summary::column(&columns, position))
            .collect();
        let kept = held.iter().map(|column| kept(&column.values)).collect();
        drop(held);
        Ok(Spilled {
            path,
            shape: columns.shape.clone(),
            rows: columns.rows,
            kept,
            known,
            labels: std::mem::take(&mut columns.labels),
        })
    }

    /// Opens the block's file, as a block that reads each column when it is first asked
    /// for, and does not count against the budget.
    pub(super) fn read(&self) -> Result<Columns> {
        let file = File::open(&self.path).with_context(|| self.failed())?;
        let reader = SerializedFileReader::new(file).with_context(|| self.failed())?;
        Ok(Columns {
            shape: self.shape.clone(),
            rows: self.rows,
            columns: self.kept.iter().map(|_| OnceCell::new()).collect(),
            lines: OnceCell::new(),
            labels: self.labels.clone(),
            counted: 0,
            file: Some(Opened {
                reader,
                kept: self.kept.clone(),
                rows: self.rows,
                path: self.path.clone(),
            }),
            failure: RefCell::new(None),
        })
    }

    fn failed(&self) -> String {
        format!("cannot read {}, which held part of a snapshot", self.path.display())
    }
}

/// The file of a spilled block, opened to read its columns.
pub(super) struct Opened {
    reader: SerializedFileReader<File>,
    kept: Vec<Kept>,
    rows: usize,
    path: PathBuf,
}

impl Opened {
    fn failed(&self) -> String {
        format!("cannot read {}, which held part of a snapshot", self.path.display())
    }

    pub(super) fn column(&self, position: usize) -> Result<Column> {
        let group = self.reader.get_row_group(0).with_context(|| self.failed())?;
        let reader = group.get_column_reader(position).with_context(|| self.failed())?;
        column(reader, self.kept[position], self.rows).with_context(|| self.failed())
    }

    pub(super) fn lines(&self) -> Result<Texts> {
        let group = self.reader.get_row_group(0).with_context(|| self.failed())?;
        let ColumnReader::ByteArrayColumnReader(mut reader) = group.get_column_reader(self.kept.len())? else {
            bail!("{}: the lines of a block are not text", self.path.display());
        };
        let (values, _) = read(&mut reader, self.rows)?;
        let mut lines = Texts::default();
        for line in &values {
            lines.push(std::str::from_utf8(line.data())?);
        }
        Ok(lines)
    }
}

impl Summary for Spilled {
    fn column(&self, position: usize) -> Option<Known> {
        self.known.get(position)?.clone()
    }
}

impl Drop for Spilled {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(directory) = self.path.parent() {
            // This fails while other blocks are still in the directory, which then stays.
            let _ = std::fs::remove_dir(directory);
        }
    }
}

fn field(name: &str, physical: Physical, repetition: Repetition) -> Result<Arc<Type>> {
    Ok(Arc::new(
        Type::primitive_type_builder(name, physical)
            .with_repetition(repetition)
            .build()?,
    ))
}

fn physical(values: &Values) -> Physical {
    match values {
        Values::Empty | Values::Int(..) | Values::Decimal(..) => Physical::INT64,
        Values::Float(_) => Physical::DOUBLE,
        Values::Bool(_) => Physical::BOOLEAN,
        Values::Coded { .. } | Values::Plain(..) | Values::Encoded(..) => Physical::BYTE_ARRAY,
    }
}

fn kept(values: &Values) -> Kept {
    match values {
        Values::Empty => Kept::Empty,
        Values::Int(_, typing) => Kept::Int(*typing),
        Values::Float(_) => Kept::Float,
        Values::Decimal(_, scale, typing) => Kept::Decimal(*scale, *typing),
        Values::Bool(_) => Kept::Bool,
        Values::Coded { typing, .. } => Kept::Coded(*typing),
        Values::Plain(_, typing) => Kept::Plain(*typing),
        Values::Encoded(..) => Kept::Encoded,
    }
}

/// The values of `rows` rows of a column, and whether each row has one.
fn read<T: DataType>(reader: &mut ColumnReaderImpl<T>, rows: usize) -> Result<(Vec<T::T>, Vec<i16>)> {
    let (mut values, mut levels) = (Vec::new(), Vec::new());
    let mut done = 0;
    while done < rows {
        let (records, _, _) = reader.read_records(rows - done, Some(&mut levels), None, &mut values)?;
        if records == 0 {
            bail!("a block's file has {done} rows, and the block had {rows}");
        }
        done += records;
    }
    Ok((values, levels))
}

/// A column of a block from its values in a file.
fn column(reader: ColumnReader, kept: Kept, rows: usize) -> Result<Column> {
    let unexpected = || anyhow::anyhow!("a column of a block's file is not of the type it was written as");
    let (values, levels) = match (reader, kept) {
        (ColumnReader::Int64ColumnReader(mut reader), Kept::Empty | Kept::Int(_) | Kept::Decimal(..)) => {
            let (values, levels) = read(&mut reader, rows)?;
            let values = match kept {
                Kept::Int(typing) => Values::Int(values, typing),
                Kept::Decimal(scale, typing) => Values::Decimal(values, scale, typing),
                _ => Values::Empty,
            };
            (values, levels)
        }
        (ColumnReader::DoubleColumnReader(mut reader), Kept::Float) => {
            let (values, levels) = read(&mut reader, rows)?;
            (Values::Float(values), levels)
        }
        (ColumnReader::BoolColumnReader(mut reader), Kept::Bool) => {
            let (values, levels) = read(&mut reader, rows)?;
            (Values::Bool(values), levels)
        }
        (ColumnReader::ByteArrayColumnReader(mut reader), Kept::Coded(_) | Kept::Plain(_) | Kept::Encoded) => {
            let (values, levels) = read(&mut reader, rows)?;
            let values = match kept {
                Kept::Coded(typing) => {
                    let mut words = Words::default();
                    let mut ordered = Vec::new();
                    let mut codes = Vec::with_capacity(values.len());
                    for value in &values {
                        let word = std::str::from_utf8(value.data())?;
                        let code = match words.get(word) {
                            Some(code) => *code,
                            None => {
                                let code = ordered.len() as u32;
                                words.insert(word.to_string(), code);
                                ordered.push(word.to_string());
                                code
                            }
                        };
                        codes.push(code);
                    }
                    Values::Coded {
                        typing,
                        words: ordered,
                        codes,
                    }
                }
                Kept::Plain(typing) => {
                    let mut texts = Texts::default();
                    for value in &values {
                        texts.push(std::str::from_utf8(value.data())?);
                    }
                    Values::Plain(texts, typing)
                }
                _ => {
                    let (mut bytes, mut ends) = (Vec::new(), Vec::with_capacity(values.len()));
                    for value in &values {
                        bytes.extend_from_slice(value.data());
                        ends.push(bytes.len() as u32);
                    }
                    Values::Encoded(bytes, ends)
                }
            };
            (values, levels)
        }
        _ => return Err(unexpected()),
    };
    let nullable = levels.contains(&0);
    let places = nullable.then(|| {
        let mut next = 0;
        levels
            .iter()
            .map(|level| match *level {
                0 => NONE,
                _ => {
                    next += 1;
                    next - 1
                }
            })
            .collect::<Vec<u32>>()
    });
    let nulls = nullable.then(|| Bits::of(rows, |row| levels[row] == 0));
    Ok(Column { values, places, nulls })
}

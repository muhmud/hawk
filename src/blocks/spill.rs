//! Blocks written to Parquet files, so that the cache can let their columns go.
//!
//! A block's file is one row group, in a directory for the process under the directory
//! `set_directory()` gave. Column `cN` holds the dense values of column N of the block,
//! and a null where its row is null. The lines of the rows, when they have them, are
//! the last column.
//!
//! NOTE: the file is removed when its block is dropped. A run that is killed leaves its
//! directory behind.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use parquet::basic::{Compression, Repetition, Type as Physical};
use parquet::column::reader::{ColumnReader, ColumnReaderImpl};
use parquet::data_type::{BoolType, ByteArray, ByteArrayType, DataType, DoubleType, Int64Type};
use parquet::file::properties::WriterProperties;
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::types::Type;

use super::{Column, Texts, Typing, Values, Words, NONE};
use crate::bits::Bits;

thread_local! {
    static DIRECTORY: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// The number of the next file.
    static NEXT: Cell<u64> = const { Cell::new(0) };
}

/// Sets the directory that blocks are written under, which is `--temp-dir`.
pub fn set_directory(directory: PathBuf) {
    DIRECTORY.set(Some(directory));
}

/// How a column of a block holds its values, which its file does not say.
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

/// Writes the columns of a block of `rows` rows to a file of its own, and gives its path.
pub(super) fn write(columns: &[Rc<Column>], rows: usize) -> Result<PathBuf> {
    let directory = DIRECTORY
        .with_borrow(Clone::clone)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("hawk-{}", std::process::id()));
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("cannot make {} for a snapshot past --memory", directory.display()))?;
    let number = NEXT.get();
    NEXT.set(number + 1);
    let path = directory.join(format!("block-{number}.parquet"));
    let written = (|| {
        let file = File::create(&path)?;
        let fields = columns
            .iter()
            .enumerate()
            .map(|(position, column)| field(&format!("c{position}"), physical(&column.values)))
            .collect::<Result<Vec<_>>>()?;
        let schema = Type::group_type_builder("block").with_fields(fields).build()?;
        let properties = WriterProperties::builder()
            .set_compression(Compression::UNCOMPRESSED)
            .build();
        let mut writer = SerializedFileWriter::new(file, Arc::new(schema), Arc::new(properties))?;
        let mut group = writer.next_row_group()?;
        for column in columns {
            let Some(mut writer) = group.next_column()? else {
                bail!("the Parquet writer has fewer columns than were declared");
            };
            let present: Vec<i16> = match &column.places {
                None => vec![1; rows],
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
        group.close()?;
        writer.close()?;
        Ok(())
    })();
    if let Err(error) = written {
        remove(&path);
        return Err(error.context(format!("cannot write {}", path.display())));
    }
    Ok(path)
}

/// Removes the file of a block that is dropped, and the directory once it is empty.
pub(super) fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
    if let Some(directory) = path.parent() {
        // This fails while other blocks are still in the directory, which then stays.
        let _ = std::fs::remove_dir(directory);
    }
}

/// The file of a block, opened to read its columns.
pub(super) struct Opened {
    reader: SerializedFileReader<File>,
    kept: Vec<Kept>,
    rows: usize,
    path: PathBuf,
}

impl Opened {
    pub(super) fn open(path: PathBuf, kept: Vec<Kept>, rows: usize) -> Result<Opened> {
        let failed = || format!("cannot read {}, which held part of a snapshot", path.display());
        let file = File::open(&path).with_context(failed)?;
        let reader = SerializedFileReader::new(file).with_context(failed)?;
        Ok(Opened {
            reader,
            kept,
            rows,
            path,
        })
    }

    pub(super) fn column(&self, position: usize) -> Result<Column> {
        let failed = || format!("cannot read {}, which held part of a snapshot", self.path.display());
        let group = self.reader.get_row_group(0).with_context(failed)?;
        let reader = group.get_column_reader(position).with_context(failed)?;
        column(reader, self.kept[position], self.rows).with_context(failed)
    }
}

fn field(name: &str, physical: Physical) -> Result<Arc<Type>> {
    Ok(Arc::new(
        Type::primitive_type_builder(name, physical)
            .with_repetition(Repetition::OPTIONAL)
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

pub(super) fn kept(values: &Values) -> Kept {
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

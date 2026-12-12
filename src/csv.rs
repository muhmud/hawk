use std::borrow::Cow;
use std::io::Write;

use anyhow::{bail, Context, Result};
use csv::StringRecord;

use crate::format::{Cursor, Source};
use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::table::{Cells, TableSink};
use crate::value::Value;

/// Pushes every row of every input of `source` into `stage`. The inputs have a header
/// row unless `source.header` says otherwise, and it must be the same in all of them.
/// `delimiter` is what divides fields: a comma, or a tab for TSV.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage, delimiter: u8) -> Result<()> {
    let mut first_header: Option<StringRecord> = None;
    let mut record = StringRecord::new();
    let has_header = source.header.unwrap_or(true);
    'inputs: for (index, input) in source.inputs.iter().enumerate() {
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(false)
            .delimiter(delimiter)
            .flexible(true)
            .from_reader(source.open(input, has_header)?);
        cursor.enter(input);
        let mut header = StringRecord::new();
        if has_header {
            reader
                .read_record(&mut header)
                .with_context(|| format!("cannot read {input}"))?;
            match &first_header {
                Some(first) if *first != header => {
                    bail!("{input} has a different header row from {}", source.inputs[0])
                }
                Some(_) => {}
                None => first_header = Some(header.clone()),
            }
        }
        if index == 0 {
            stage.start(&match &source.columns {
                Some(columns) => Layout::named(columns),
                None if has_header => Layout::named(&header),
                None => Layout::unknown(),
            })?;
        }
        while reader
            .read_record(&mut record)
            .with_context(|| format!("cannot read {input}"))?
        {
            cursor.advance();
            stage.push(&record)?;
            if stage.done() {
                break 'inputs;
            }
        }
    }
    stage.finish()
}

/// NOTE: CSV cannot tell an empty field from a missing one, so both read as `Value::Null`.
impl Record for StringRecord {
    fn len(&self) -> usize {
        self.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        match self.get(position) {
            None | Some("") => Value::Null,
            Some(field) => Value::Text(Cow::Borrowed(field)),
        }
    }
}

/// A sink that writes the rows pushed into it as CSV, with `delimiter` between fields,
/// after a header row if `header` is set.
pub fn sink(writer: Box<dyn Write>, delimiter: u8, header: bool) -> TableSink<CsvCells> {
    TableSink::new(
        CsvCells(
            csv::WriterBuilder::new()
                .delimiter(delimiter)
                .flexible(true)
                .from_writer(writer),
        ),
        header,
    )
}

pub struct CsvCells(csv::Writer<Box<dyn Write>>);

impl Cells for CsvCells {
    fn cell(&mut self, text: &str) -> Result<()> {
        self.0.write_field(text)?;
        Ok(())
    }

    fn end_row(&mut self) -> Result<()> {
        self.0.write_record(None::<&[u8]>)?;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.0.flush()?;
        Ok(())
    }
}

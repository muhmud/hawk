use std::borrow::Cow;
use std::io::Write;

use anyhow::{bail, Context, Result};
use csv::StringRecord;

use crate::format::Source;
use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::value::Value;

/// Pushes every row of every input of `source` into `stage`. With `source.header` set,
/// the inputs must all have the same header row.
pub fn read(source: &Source, stage: &mut dyn Stage) -> Result<()> {
    let mut first_header: Option<StringRecord> = None;
    let mut record = StringRecord::new();
    for (index, input) in source.inputs.iter().enumerate() {
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(false)
            .flexible(true)
            .from_reader(input.open()?);
        let mut header = StringRecord::new();
        if source.header {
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
                None if source.header => Layout::named(&header),
                None => Layout::unknown(),
            })?;
        }
        while reader
            .read_record(&mut record)
            .with_context(|| format!("cannot read {input}"))?
        {
            stage.push(&record)?;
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

/// Writes the rows pushed into it as CSV.
pub struct CsvSink {
    writer: csv::Writer<Box<dyn Write>>,
    fields: Fields,
}

/// How `CsvSink` finds the fields of a row.
enum Fields {
    /// By position, in the order the record has them.
    Positional,
    /// Not decided yet: the first record gives the names, if it has any.
    FromFirstRecord,
    /// By these names, for a stream whose records name their own fields.
    Named(Vec<String>),
}

impl CsvSink {
    pub fn new(writer: Box<dyn Write>) -> Self {
        CsvSink {
            writer: csv::WriterBuilder::new().flexible(true).from_writer(writer),
            fields: Fields::Positional,
        }
    }

    fn end_row(&mut self) -> Result<()> {
        self.writer.write_record(None::<&[u8]>)?;
        Ok(())
    }
}

impl Stage for CsvSink {
    /// Writes a header row if any column has a name. An unnamed column is given its
    /// 1-based position as its name, e.g. `select { 1, total = f }` on an input without
    /// a header writes `1,total`.
    fn start(&mut self, layout: &Layout) -> Result<()> {
        if layout.names_in_records() {
            self.fields = Fields::FromFirstRecord;
        }
        let Some(columns) = layout.columns() else {
            return Ok(());
        };
        if columns.iter().all(Option::is_none) {
            return Ok(());
        }
        for (position, name) in columns.iter().enumerate() {
            match name {
                Some(name) => self.writer.write_field(name)?,
                None => self.writer.write_field((position + 1).to_string())?,
            }
        }
        self.end_row()
    }

    /// NOTE: when records name their own fields, the columns are those of the first
    /// record. A field that a later record lacks is written empty, and one that only a
    /// later record has is an error.
    fn push(&mut self, record: &dyn Record) -> Result<()> {
        if matches!(self.fields, Fields::FromFirstRecord) {
            self.fields = match record.named() {
                true => {
                    let names: Vec<String> = (0..record.len())
                        .filter_map(|position| record.name(position).map(str::to_string))
                        .collect();
                    self.writer.write_record(&names)?;
                    Fields::Named(names)
                }
                false => Fields::Positional,
            };
        }
        match &self.fields {
            Fields::Named(names) => {
                let found = names.iter().filter(|name| record.field(name).is_some()).count();
                if found < record.len() {
                    let extra = (0..record.len())
                        .filter_map(|position| record.name(position))
                        .find(|name| !names.iter().any(|column| column == name));
                    bail!(
                        "a row has the column \"{}\", which is not in the header ({}) taken from the first row; \
                         use expect or select to set the columns",
                        extra.unwrap_or_default(),
                        names.join(", ")
                    );
                }
                for name in names {
                    match record.field(name) {
                        Some(value) => self.writer.write_field(value.text().as_bytes())?,
                        None => self.writer.write_field("")?,
                    }
                }
            }
            Fields::Positional | Fields::FromFirstRecord => {
                for position in 0..record.len() {
                    self.writer.write_field(record.get(position).text().as_bytes())?;
                }
            }
        }
        self.end_row()
    }

    fn finish(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }
}

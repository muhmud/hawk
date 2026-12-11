use std::borrow::Cow;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use csv::StringRecord;

use crate::record::{Layout, Record};
use crate::stage::Stage;
use crate::value::Value;

#[derive(Clone, Debug)]
pub enum Input {
    Stdin,
    File(PathBuf),
}

impl Input {
    fn open(&self) -> Result<Box<dyn Read>> {
        Ok(match self {
            Input::Stdin => Box::new(io::stdin().lock()),
            Input::File(path) => Box::new(File::open(path)?),
        })
    }
}

impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Input::Stdin => write!(f, "standard input"),
            Input::File(path) => write!(f, "{}", path.display()),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Output {
    Stdout,
    File(PathBuf),
}

/// Reads one or more CSV inputs as a single stream.
#[derive(Clone, Debug)]
pub struct CsvSource {
    pub inputs: Vec<Input>,
    /// Whether the first row of each input holds the column names.
    pub header: bool,
    /// Column names to use in place of those in the header row, if any.
    pub columns: Option<Vec<String>>,
}

impl CsvSource {
    /// Pushes every row of every input into `stage`. With `header` set, the inputs must
    /// all have the same header row.
    pub fn run(&self, stage: &mut dyn Stage) -> Result<()> {
        let mut first_header: Option<StringRecord> = None;
        let mut record = StringRecord::new();
        for (index, input) in self.inputs.iter().enumerate() {
            let reader = input.open().with_context(|| format!("cannot open {input}"))?;
            let mut reader = csv::ReaderBuilder::new()
                .has_headers(false)
                .flexible(true)
                .from_reader(reader);
            let mut header = StringRecord::new();
            if self.header {
                reader
                    .read_record(&mut header)
                    .with_context(|| format!("cannot read {input}"))?;
                match &first_header {
                    Some(first) if *first != header => {
                        bail!("{input} has a different header row from {}", self.inputs[0])
                    }
                    Some(_) => {}
                    None => first_header = Some(header.clone()),
                }
            }
            if index == 0 {
                stage.start(&self.layout(&header))?;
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

    fn layout(&self, header: &StringRecord) -> Layout {
        match &self.columns {
            Some(columns) => Layout::named(columns),
            None if self.header => Layout::named(header),
            None => Layout::unknown(),
        }
    }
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
}

impl CsvSink {
    pub fn new(output: &Output) -> Result<Self> {
        let writer: Box<dyn Write> = match output {
            Output::Stdout => Box::new(io::stdout().lock()),
            Output::File(path) => {
                Box::new(File::create(path).with_context(|| format!("cannot create {}", path.display()))?)
            }
        };
        Ok(CsvSink {
            writer: csv::WriterBuilder::new().flexible(true).from_writer(writer),
        })
    }
}

impl Stage for CsvSink {
    /// Writes a header row if any column has a name. An unnamed column is given its
    /// 1-based position as its name, e.g. `select { 1, total = f }` on an input without
    /// a header writes `1,total`.
    fn start(&mut self, layout: &Layout) -> Result<()> {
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
        self.writer.write_record(None::<&[u8]>)?;
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        for position in 0..record.len() {
            self.writer.write_field(record.get(position).text().as_bytes())?;
        }
        self.writer.write_record(None::<&[u8]>)?;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }
}

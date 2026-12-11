use std::path::Path;

use anyhow::{bail, Result};

use crate::csv::{self, CsvSink};
use crate::io::{Input, Output};
use crate::json::{self, JsonSink};
use crate::stage::Stage;

/// A data format that hawk reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, clap::ValueEnum)]
pub enum Format {
    Csv,
    Json,
}

impl Format {
    /// The format called `name` in a program, e.g. `{ format = "json" }`.
    pub fn named(name: &str) -> Option<Format> {
        match name {
            "csv" => Some(Format::Csv),
            "json" => Some(Format::Json),
            _ => None,
        }
    }

    /// The format that the extension of `path` stands for, if it is a known one.
    pub fn of_path(path: &Path) -> Option<Format> {
        match path.extension()?.to_str()? {
            "csv" => Some(Format::Csv),
            "json" | "jsonl" | "ndjson" => Some(Format::Json),
            _ => None,
        }
    }

    /// A stage that writes the rows pushed into it to `output` in this format.
    pub fn sink(self, output: &Output) -> Result<Box<dyn Stage>> {
        let writer = output.create()?;
        Ok(match self {
            Format::Csv => Box::new(CsvSink::new(writer)),
            Format::Json => Box::new(JsonSink::new(writer)),
        })
    }
}

/// One or more inputs that are read as a single stream.
#[derive(Clone, Debug)]
pub struct Source {
    pub inputs: Vec<Input>,
    /// The format of every input. When `None`, `format()` works it out.
    pub format: Option<Format>,
    /// CSV: whether the first row of each input holds the column names.
    pub header: bool,
    /// CSV: column names to use in place of those in the header row, if any.
    pub columns: Option<Vec<String>>,
    /// JSON: the dotted path of the array that holds the rows, e.g. `data.orders`.
    pub rows: Option<String>,
}

impl Source {
    /// The format of the inputs: the one given, or the one the first input's extension
    /// stands for, or CSV. Standard input is JSON if it starts with `{` or `[`.
    /// NOTE: for standard input this waits for the first input to arrive.
    pub fn format(&self) -> Format {
        let detected = || match self.inputs.first() {
            Some(Input::File(path)) => Format::of_path(path),
            Some(Input::Stdin) if Input::stdin_looks_like_json() => Some(Format::Json),
            _ => None,
        };
        self.format.or_else(detected).unwrap_or(Format::Csv)
    }

    /// Pushes every row of every input into `stage`.
    pub fn run(&self, stage: &mut dyn Stage) -> Result<()> {
        match self.format() {
            Format::Csv if self.rows.is_some() => bail!("source: \"rows\" applies to JSON only"),
            Format::Csv => csv::read(self, stage),
            Format::Json if self.columns.is_some() => bail!("source: \"columns\" applies to CSV only"),
            Format::Json => json::read(self, stage),
        }
    }
}

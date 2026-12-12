use std::path::Path;

use anyhow::{bail, Result};

use crate::csv;
use crate::io::{Input, Output};
use crate::json::{self, JsonSink};
use crate::stage::Stage;
use crate::text;

/// A data format that hawk reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, clap::ValueEnum)]
pub enum Format {
    Csv,
    Json,
    /// Lines of fields divided by spaces, as awk reads them.
    Text,
}

impl Format {
    /// The format called `name` in a program, e.g. `{ format = "json" }`.
    pub fn named(name: &str) -> Option<Format> {
        match name {
            "csv" => Some(Format::Csv),
            "json" => Some(Format::Json),
            "text" => Some(Format::Text),
            _ => None,
        }
    }

    /// The format that the extension of `path` stands for, if it is a known one.
    pub fn of_path(path: &Path) -> Option<Format> {
        match path.extension()?.to_str()? {
            "csv" => Some(Format::Csv),
            "json" | "jsonl" | "ndjson" => Some(Format::Json),
            "txt" | "log" => Some(Format::Text),
            _ => None,
        }
    }

    /// A stage that writes the rows pushed into it to `output` in this format.
    pub fn sink(self, output: &Output) -> Result<Box<dyn Stage>> {
        let writer = output.create()?;
        Ok(match self {
            Format::Csv => Box::new(csv::sink(writer)),
            Format::Json => Box::new(JsonSink::new(writer)),
            Format::Text => Box::new(text::sink(writer)),
        })
    }
}

/// One or more inputs that are read as a single stream.
#[derive(Clone, Debug)]
pub struct Source {
    pub inputs: Vec<Input>,
    /// The format of every input. When `None`, `format()` works it out.
    pub format: Option<Format>,
    /// CSV and text: whether the first row of each input holds the column names. When
    /// `None`, CSV has a header row and text does not.
    pub header: Option<bool>,
    /// CSV and text: column names to use in place of those in the header row, if any.
    pub columns: Option<Vec<String>>,
    /// Text: the string that divides fields. When `None` or a single space, runs of
    /// spaces and tabs do.
    pub separator: Option<String>,
    /// JSON: the dotted path of the array that holds the rows, e.g. `data.orders`.
    pub rows: Option<String>,
}

impl Source {
    /// The format of the inputs: the one given, or the one the first input's extension
    /// stands for, or text. Standard input is JSON if it starts with `{` or `[`.
    /// NOTE: for standard input this waits for the first input to arrive.
    pub fn format(&self) -> Format {
        let detected = || match self.inputs.first() {
            Some(Input::File(path)) => Format::of_path(path),
            Some(Input::Stdin) if Input::stdin_looks_like_json() => Some(Format::Json),
            _ => None,
        };
        self.format.or_else(detected).unwrap_or(Format::Text)
    }

    /// Pushes every row of every input into `stage`.
    pub fn run(&self, stage: &mut dyn Stage) -> Result<()> {
        let format = self.format();
        if self.rows.is_some() && format != Format::Json {
            bail!("source: \"rows\" applies to JSON only");
        }
        if self.columns.is_some() && format == Format::Json {
            bail!("source: \"columns\" applies to CSV and text only");
        }
        if self.separator.is_some() && format != Format::Text {
            bail!("source: \"separator\" (-F) applies to text only");
        }
        match format {
            Format::Csv => csv::read(self, stage),
            Format::Json => json::read(self, stage),
            Format::Text => text::read(self, stage),
        }
    }
}

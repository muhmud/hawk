//! Reads the rows of a sheet of a spreadsheet file: Excel (`.xlsx`, `.xlsm`, `.xlsb`,
//! `.xls`) or OpenDocument (`.ods`).
//!
//! The sheet is `source.table`, or the first one. Its first row names the columns
//! unless `source.header` says otherwise. A cell gives:
//!   a number      an integer if it is whole, and otherwise a decimal
//!   a date        a date, or a datetime if it has a time of day
//!   an error      null, as an empty cell does
//!
//! NOTE: a formula gives the value the file holds for it, which is what the
//! application that saved the file worked out. Nothing is calculated here.

use std::borrow::Cow;

use anyhow::{anyhow, bail, Context, Result};
use calamine::{open_workbook_auto, Data, Reader};

use crate::format::{Cursor, Source};
use crate::io::Input;
use crate::record::Layout;
use crate::scalar::{self, Kind};
use crate::stage::Stage;
use crate::value::{self, Value};

fn value(cell: &Data) -> Value<'static> {
    let text = |text: String| Value::Str(Cow::Owned(text));
    match cell {
        Data::Empty | Data::Error(_) => Value::Null,
        Data::Bool(value) => Value::Bool(*value),
        Data::Int(value) => Value::Int(*value),
        Data::Float(number) if number.fract() == 0.0 && number.abs() < 9e15 => Value::Int(*number as i64),
        Data::Float(number) => value::number(&number.to_string()).unwrap_or(Value::Float(*number)),
        Data::String(value) | Data::DateTimeIso(value) | Data::DurationIso(value) => text(value.clone()),
        Data::DateTime(moment) if moment.is_duration() => Value::Float(moment.as_f64()),
        Data::DateTime(moment) => {
            let (year, month, day, hour, minute, second, _) = moment.to_ymd_hms_milli();
            let date = format!("{year:04}-{month:02}-{day:02}");
            let (kind, written) = match (hour, minute, second) {
                (0, 0, 0) => (Kind::Date, date),
                _ => (Kind::DateTime, format!("{date}T{hour:02}:{minute:02}:{second:02}")),
            };
            scalar::convert(kind, &text(written.clone())).unwrap_or(text(written))
        }
    }
}

/// Pushes every row of the sheet into `stage`, for each input of `source`.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    let has_header = source.header.unwrap_or(true);
    let mut columns: Option<Vec<String>> = None;
    for (index, input) in source.inputs.iter().enumerate() {
        let Input::File(path) = input else {
            bail!("a spreadsheet is read from a file, not from {input}");
        };
        let mut book = open_workbook_auto(path).map_err(|error| anyhow!("cannot open {input}: {error}"))?;
        let sheets = book.sheet_names();
        let sheet = match &source.table {
            Some(sheet) if sheets.contains(sheet) => sheet.clone(),
            Some(sheet) => bail!("{input} has no sheet \"{sheet}\"; its sheets are {}", sheets.join(", ")),
            None => sheets
                .first()
                .cloned()
                .with_context(|| format!("{input} has no sheets"))?,
        };
        let range = book
            .worksheet_range(&sheet)
            .map_err(|error| anyhow!("cannot read {input}: {error}"))?;
        let mut rows = range.rows();
        let header: Vec<String> = match has_header {
            true => rows
                .next()
                .unwrap_or_default()
                .iter()
                .map(|cell| value(cell).text().into_owned())
                .collect(),
            false => Vec::new(),
        };
        match &columns {
            Some(first) if *first != header => bail!("{input} has a different header row from {}", source.inputs[0]),
            Some(_) => {}
            None => columns = Some(header.clone()),
        }
        if index == 0 {
            stage.start(&match &source.columns {
                Some(columns) => Layout::named(columns),
                None if has_header => Layout::named(&header),
                None => Layout::unknown(),
            })?;
        }
        cursor.enter(input);
        for row in rows {
            if row.iter().all(|cell| matches!(cell, Data::Empty)) {
                continue;
            }
            cursor.advance();
            stage.push(&row.iter().map(value).collect::<Vec<_>>())?;
            if stage.done() {
                return stage.finish();
            }
        }
    }
    stage.finish()
}

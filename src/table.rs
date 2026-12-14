//! Writes rows as lines of fields, for the formats that have a header row and no
//! nesting: CSV and text.

use anyhow::{bail, Result};

use crate::listen;
use crate::record::{Layout, Record};
use crate::stage::{Compiled, Stage, Writing, Written};

/// Writes fields and row ends in one format.
pub trait Cells {
    fn cell(&mut self, text: &str) -> Result<()>;

    fn end_row(&mut self) -> Result<()>;

    /// Writes `record` as a whole row if the format keeps rows it read as they were.
    /// Returns whether it wrote the row.
    fn whole(&mut self, _record: &dyn Record) -> Result<bool> {
        Ok(false)
    }

    fn flush(&mut self) -> Result<()>;

    /// How a thread writes a row as this does, if it can.
    fn writing(&self) -> Option<Writing> {
        None
    }

    /// Writes rows that a thread wrote as `writing()` gave.
    fn written(&mut self, _bytes: &[u8]) -> Result<()> {
        bail!("rows written by a thread were given to a sink that cannot take them")
    }
}

/// Writes the rows pushed into it through `cells`.
pub struct TableSink<C> {
    cells: C,
    /// Whether to write the column names as a first row.
    header: bool,
    fields: Fields,
}

/// How `TableSink` finds the fields of a row.
enum Fields {
    /// By position, in the order the record has them.
    Positional,
    /// Not decided yet: the first record gives the names, if it has any.
    FromFirstRecord,
    /// By these names, for a stream whose records name their own fields.
    Named(Vec<String>),
}

impl<C: Cells> TableSink<C> {
    pub fn new(cells: C, header: bool) -> Self {
        TableSink {
            cells,
            header,
            fields: Fields::Positional,
        }
    }
}

impl<C: Cells> Stage for TableSink<C> {
    /// Writes a header row if `header` is set and any column has a name. An unnamed column is given its
    /// 1-based position as its name, e.g. `select { 1, total = f }` on an input without
    /// a header writes `1,total` as CSV.
    fn start(&mut self, layout: &Layout) -> Result<()> {
        if layout.names_in_records() {
            self.fields = Fields::FromFirstRecord;
        }
        let Some(columns) = layout.columns() else {
            return Ok(());
        };
        if !self.header || columns.iter().all(Option::is_none) {
            return Ok(());
        }
        for (position, name) in columns.iter().enumerate() {
            match name {
                Some(name) => self.cells.cell(name)?,
                None => self.cells.cell(&(position + 1).to_string())?,
            }
        }
        self.cells.end_row()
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
                    if self.header {
                        for name in &names {
                            self.cells.cell(name)?;
                        }
                        self.cells.end_row()?;
                    }
                    Fields::Named(names)
                }
                false => Fields::Positional,
            };
        }
        match &self.fields {
            // A row whose fields are those of the header, in its order, as most are.
            Fields::Named(names)
                if record.len() == names.len()
                    && names
                        .iter()
                        .enumerate()
                        .all(|(place, name)| record.name(place) == Some(name)) =>
            {
                for place in 0..names.len() {
                    self.cells.cell(&record.get(place).text())?;
                }
            }
            Fields::Named(names) => {
                let found = names.iter().filter(|name| record.field(name).is_some()).count();
                if found < record.len() {
                    let extra = (0..record.len())
                        .filter_map(|position| record.name(position))
                        .find(|name| !names.iter().any(|column| column == name));
                    if !record.named() {
                        bail!(
                            "a row has no column names, and the rows before it have the columns {}; \
                             use expect or select to set the columns",
                            names.join(", ")
                        );
                    }
                    bail!(
                        "a row has the column \"{}\", which is not in the header ({}) taken from the first row; \
                         use expect or select to set the columns",
                        extra.unwrap_or_default(),
                        names.join(", ")
                    );
                }
                for name in names {
                    match record.field(name) {
                        Some(value) => self.cells.cell(&value.text())?,
                        None => self.cells.cell("")?,
                    }
                }
            }
            Fields::Positional | Fields::FromFirstRecord => {
                if self.cells.whole(record)? {
                    return Ok(());
                }
                for position in 0..record.len() {
                    self.cells.cell(&record.get(position).text())?;
                }
            }
        }
        self.cells.end_row()?;
        if listen::live() {
            self.cells.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.cells.flush()
    }

    fn finish(&mut self) -> Result<()> {
        self.cells.flush()
    }

    /// NOTE: when records name their own fields, the header is that of the first row,
    /// which a thread does not know, so such rows are not written on threads.
    fn compiled(&self) -> Option<Compiled> {
        if !matches!(self.fields, Fields::Positional) {
            return None;
        }
        Some(Compiled {
            tests: Vec::new(),
            columns: None,
            keys: None,
            writing: self.cells.writing()?,
        })
    }

    fn write(&mut self, written: Written) -> Result<()> {
        self.cells.written(&written.bytes)?;
        if listen::live() {
            self.cells.flush()?;
        }
        Ok(())
    }
}

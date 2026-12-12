//! Reads the rows of a query or a table of a SQLite database file.
//!
//! SQLite stores integers, floats, text and blobs. A column's declared type says what
//! its text holds, so text in a column declared as below is converted, and kept as text
//! if it does not convert:
//!   DECIMAL, NUMERIC       decimal, as are the numbers in such a column
//!   DATETIME, TIMESTAMP    timestamp if it has an offset, and otherwise datetime
//!   DATE                   date
//!   TIME                   time
//!   UUID, GUID             uuid
//!   JSON                   an array or object
//! An integer in a column declared BOOLEAN is a boolean, and a blob is bytes.

use std::borrow::Cow;

use anyhow::{bail, Context, Result};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};

use crate::format::{Cursor, Source};
use crate::io::Input;
use crate::record::Layout;
use crate::scalar::{self, Kind, Scalar};
use crate::stage::Stage;
use crate::value::Value;

/// What a column's declared type says its values are.
#[derive(Clone, Copy)]
enum Declared {
    Plain,
    Boolean,
    Json,
    /// Text that converts to one of these kinds, tried in order.
    Kinds(&'static [Kind]),
}

impl Declared {
    fn of(declared: Option<&str>) -> Declared {
        let declared = declared.unwrap_or_default().to_ascii_uppercase();
        let has = |part: &str| declared.contains(part);
        match () {
            _ if has("BOOL") => Declared::Boolean,
            _ if has("JSON") => Declared::Json,
            _ if has("DEC") || has("NUMERIC") => Declared::Kinds(&[Kind::Decimal]),
            _ if has("DATETIME") || has("TIMESTAMP") => Declared::Kinds(&[Kind::Timestamp, Kind::DateTime]),
            _ if has("DATE") => Declared::Kinds(&[Kind::Date]),
            _ if has("TIME") => Declared::Kinds(&[Kind::Time]),
            _ if has("UUID") || has("GUID") => Declared::Kinds(&[Kind::Uuid]),
            _ => Declared::Plain,
        }
    }

    /// A number as the column declares it. NOTE: SQLite stores a number put in a
    /// `DECIMAL` column as an integer or a float, so `12.50` comes back as `12.5`.
    fn number(self, number: Value<'static>) -> Value<'static> {
        match self {
            Declared::Kinds([Kind::Decimal]) => scalar::convert(Kind::Decimal, &number).unwrap_or(number),
            _ => number,
        }
    }

    fn value(self, value: ValueRef<'_>) -> Value<'static> {
        let text = match value {
            ValueRef::Null => return Value::Null,
            ValueRef::Integer(value) if matches!(self, Declared::Boolean) => return Value::Bool(value != 0),
            ValueRef::Integer(value) => return self.number(Value::Int(value)),
            ValueRef::Real(value) => return self.number(Value::Float(value)),
            ValueRef::Blob(bytes) => return Value::Scalar(Scalar::Bytes(bytes.to_vec())),
            ValueRef::Text(text) => String::from_utf8_lossy(text).into_owned(),
        };
        let converted = match self {
            Declared::Json => serde_json::from_str::<Value<'static>>(&text).ok(),
            Declared::Kinds(kinds) => {
                // Text without an offset is a datetime. `Kind::Timestamp` would read it as UTC.
                let offset = text.ends_with('Z') || text.rfind(['+', '-']).is_some_and(|sign| sign > 10);
                let value = Value::Str(Cow::Borrowed(&text));
                kinds
                    .iter()
                    .filter(|kind| **kind != Kind::Timestamp || offset)
                    .find_map(|kind| scalar::convert(*kind, &value).ok())
            }
            Declared::Plain | Declared::Boolean => None,
        };
        converted.unwrap_or(Value::Str(Cow::Owned(text)))
    }
}

/// The query that `source` asks for: its `query`, or every row of its `table`, or of the
/// database's only table.
fn query(source: &Source, connection: &Connection, input: &Input) -> Result<String> {
    let whole = |table: &str| format!("select * from \"{}\"", table.replace('"', "\"\""));
    match (&source.query, &source.table) {
        (Some(_), Some(_)) => bail!("source: give a query or a table, not both"),
        (Some(query), None) => Ok(query.clone()),
        (None, Some(table)) => Ok(whole(table)),
        (None, None) => {
            let mut tables = connection.prepare(
                "select name from sqlite_schema where type in ('table', 'view') and name not like 'sqlite_%' order by name",
            )?;
            let tables: Vec<String> = tables
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            match tables.as_slice() {
                [table] => Ok(whole(table)),
                [] => bail!("{input} has no tables"),
                tables => bail!(
                    "{input} has more than one table ({}); give a table or a query",
                    tables.join(", ")
                ),
            }
        }
    }
}

/// Pushes every row of the query into `stage`, for each input of `source`, which must
/// give the same columns.
pub fn read(source: &Source, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
    let mut columns: Option<Vec<String>> = None;
    for input in &source.inputs {
        let Input::File(path) = input else {
            bail!("a SQLite database is read from a file, not from {input}");
        };
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("cannot open {input}"))?;
        let query = query(source, &connection, input)?;
        let mut statement = connection
            .prepare(&query)
            .with_context(|| format!("cannot query {input}"))?;
        let names: Vec<String> = statement.column_names().map(str::to_string).collect();
        let declared: Vec<Declared> = statement
            .columns()
            .map(|column| Declared::of(column.decl_type()))
            .collect();
        match &columns {
            Some(first) if *first != names => bail!("{input} gives different columns from {}", source.inputs[0]),
            Some(_) => {}
            None => {
                stage.start(&Layout::named(&names))?;
                columns = Some(names);
            }
        }
        cursor.enter(input);
        let mut rows = statement.query([]).with_context(|| format!("cannot query {input}"))?;
        while let Some(row) = rows.next().with_context(|| format!("cannot read {input}"))? {
            let mut values = Vec::with_capacity(declared.len());
            for (place, declared) in declared.iter().enumerate() {
                values.push(declared.value(row.get_ref(place)?));
            }
            cursor.advance();
            stage.push(&values)?;
            if stage.done() {
                return stage.finish();
            }
        }
    }
    stage.finish()
}

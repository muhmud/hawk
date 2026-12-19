//! MySQL. A prepared transaction is an XA transaction with the id as its global part.
//!
//! NOTE: to list the prepared ones, as `recover()` does, the user needs the privilege
//! `XA_RECOVER_ADMIN`.

use std::time::Duration;

use anyhow::{anyhow, ensure, Result};
use mysql::consts::{ColumnFlags, ColumnType};
use mysql::prelude::{Protocol, Queryable};
use mysql::{Column, Conn, Error, OptsBuilder, Params, QueryResult, Value as Cell};

use super::{json, scalar, Answer, Connection, Refused};
use crate::scalar::{Kind, Scalar};
use crate::value::Value;

/// The longest id that MySQL takes.
const LONGEST_ID: usize = 64;

/// `ER_LOCK_DEADLOCK`, for which MySQL rolls back the whole transaction.
const DEADLOCK: u16 = 1213;

/// The character set of a column that holds bytes.
const BINARY: u16 = 63;

struct MySql {
    connection: Conn,
    spoiled: bool,
}

pub(super) fn open(url: &str, timeout: Duration) -> Result<Box<dyn Connection>> {
    let address = super::address(url, 3306)?;
    let options = OptsBuilder::new()
        .user(Some(address.user))
        .pass(Some(address.password))
        .ip_or_hostname(Some(address.host))
        .tcp_port(address.port)
        .db_name(Some(address.database).filter(|name| !name.is_empty()))
        .prefer_socket(false)
        .tcp_connect_timeout(Some(timeout))
        .read_timeout(Some(timeout))
        .write_timeout(Some(timeout))
        .init(vec!["SET time_zone = '+00:00'"]);
    Ok(Box::new(MySql {
        connection: Conn::new(options)?,
        spoiled: false,
    }))
}

/// `id` as the literal of its bytes.
fn literal(id: &str) -> String {
    let digits: String = id.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("X'{digits}'")
}

impl Connection for MySql {
    fn run(&mut self, sql: &str, params: &[Value<'_>]) -> Result<Answer> {
        // MySQL refuses some statements, such as `XA START`, when they are prepared.
        let outcome = match params.is_empty() {
            true => self
                .connection
                .query_iter(sql)
                .map_err(anyhow::Error::from)
                .and_then(taken),
            false => {
                let params = Params::Positional(params.iter().map(parameter).collect());
                self.connection
                    .exec_iter(sql, params)
                    .map_err(anyhow::Error::from)
                    .and_then(taken)
            }
        };
        match outcome {
            Ok(answer) => {
                if ["BEGIN", "ROLLBACK", "XA START", "XA ROLLBACK"]
                    .iter()
                    .any(|verb| sql.starts_with(verb))
                {
                    self.spoiled = false;
                }
                Ok(answer)
            }
            Err(error) => match error.downcast::<Error>() {
                Ok(Error::MySqlError(refused)) => {
                    self.spoiled |= refused.code == DEADLOCK;
                    Err(anyhow!(Refused {
                        code: refused.code.to_string(),
                        message: refused.message,
                    }))
                }
                Ok(error) => Err(error.into()),
                Err(error) => Err(error),
            },
        }
    }

    fn spoiled(&self) -> bool {
        self.spoiled
    }

    fn begin(&self, id: &str) -> Result<String> {
        ensure!(
            id.len() <= LONGEST_ID,
            "the id of a prepared transaction has at most {LONGEST_ID} bytes"
        );
        Ok(format!("XA START {}", literal(id)))
    }

    fn preparing(&self, id: &str) -> Result<Vec<String>> {
        let id = literal(id);
        Ok(vec![format!("XA END {id}"), format!("XA PREPARE {id}")])
    }

    fn abandon(&self, id: &str) -> Result<Vec<String>> {
        let id = literal(id);
        Ok(vec![format!("XA END {id}"), format!("XA ROLLBACK {id}")])
    }

    fn settle(&self, id: &str, commit: bool) -> Result<String> {
        let verb = if commit { "COMMIT" } else { "ROLLBACK" };
        Ok(format!("XA {verb} {}", literal(id)))
    }

    /// 1397 is `ER_XAER_NOTA`.
    fn unknown(&self, code: &str) -> bool {
        code == "1397"
    }

    fn prepared(&mut self) -> Result<Vec<String>> {
        let rows: Vec<(i64, usize, usize, Vec<u8>)> = self.connection.query("XA RECOVER")?;
        let ids = rows.into_iter().filter(|(_, _, branch, _)| *branch == 0);
        Ok(ids.filter_map(|(.., id)| String::from_utf8(id).ok()).collect())
    }
}

/// The rows of the first result of a statement.
fn taken<P: Protocol>(mut result: QueryResult<'_, '_, '_, P>) -> Result<Answer> {
    let mut answer = Answer {
        changed: result.affected_rows(),
        ..Answer::default()
    };
    if let Some(rows) = result.iter() {
        let columns: Vec<Column> = rows.columns().as_ref().to_vec();
        if !columns.is_empty() {
            answer.columns = Some(columns.iter().map(|column| column.name_str().into_owned()).collect());
        }
        for row in rows {
            let row: Vec<Value<'static>> = row?
                .unwrap()
                .into_iter()
                .zip(&columns)
                .map(|(cell, column)| value(cell, column))
                .collect();
            answer.rows.push(&row)?;
        }
    }
    answer.rows.finish()?;
    Ok(answer)
}

fn parameter(value: &Value<'_>) -> Cell {
    match value {
        Value::Null => Cell::NULL,
        Value::Bool(value) => Cell::Int(i64::from(*value)),
        Value::Int(value) => Cell::Int(*value),
        Value::Float(value) => Cell::Double(*value),
        Value::Scalar(Scalar::Bytes(bytes)) => Cell::Bytes(bytes.clone()),
        // MySQL takes no `Z`, and the session is in UTC.
        Value::Scalar(Scalar::Timestamp(at)) => {
            Cell::Bytes(at.to_string().trim_end_matches('Z').to_string().into_bytes())
        }
        Value::Array(_) | Value::Object(_) => Cell::Bytes(crate::json::text(value).into_bytes()),
        value => Cell::Bytes(value.text().into_owned().into_bytes()),
    }
}

/// The value of `cell`, which is bytes of text if the statement had no parameters.
fn value(cell: Cell, column: &Column) -> Value<'static> {
    use ColumnType::*;
    let bytes = match cell {
        Cell::NULL => return Value::Null,
        Cell::Int(value) => return Value::Int(value),
        Cell::UInt(value) => return whole(&value.to_string()),
        Cell::Float(value) => return value.to_string().parse().map_or(Value::Null, Value::Float),
        Cell::Double(value) => return Value::Float(value),
        // A date or a time of a statement with parameters, as the text the others have.
        cell @ Cell::Date(..) => {
            let text = cell.as_sql(true);
            let text = text.trim_matches('\'');
            let date = text.split(' ').next().unwrap_or_default();
            let text = if column.column_type() == MYSQL_TYPE_DATE {
                date
            } else {
                text
            };
            text.as_bytes().to_vec()
        }
        Cell::Time(negative, days, hours, minutes, seconds, micros) => {
            let sign = if negative { "-" } else { "" };
            let hours = days * 24 + u32::from(hours);
            let mut text = format!("{sign}{hours:02}:{minutes:02}:{seconds:02}");
            if micros > 0 {
                text.push_str(&format!(".{micros:06}"));
            }
            text.into_bytes()
        }
        Cell::Bytes(bytes) => bytes,
    };
    let kind = column.column_type();
    let binary = column.character_set() == BINARY && column.flags().contains(ColumnFlags::BINARY_FLAG);
    let of_bytes = matches!(
        kind,
        MYSQL_TYPE_STRING
            | MYSQL_TYPE_VAR_STRING
            | MYSQL_TYPE_VARCHAR
            | MYSQL_TYPE_BLOB
            | MYSQL_TYPE_TINY_BLOB
            | MYSQL_TYPE_MEDIUM_BLOB
            | MYSQL_TYPE_LONG_BLOB
    ) && binary;
    let text = match String::from_utf8(bytes) {
        Ok(text) if !of_bytes && kind != MYSQL_TYPE_BIT && kind != MYSQL_TYPE_GEOMETRY => text,
        Ok(text) => return Value::Scalar(Scalar::Bytes(text.into_bytes())),
        Err(error) => return Value::Scalar(Scalar::Bytes(error.into_bytes())),
    };
    match kind {
        MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_INT24 | MYSQL_TYPE_LONG | MYSQL_TYPE_LONGLONG
        | MYSQL_TYPE_YEAR => whole(&text),
        MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE => text.parse().map_or(Value::Null, Value::Float),
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => scalar(Kind::Decimal, &text),
        MYSQL_TYPE_JSON => json(&text),
        MYSQL_TYPE_DATE => scalar(Kind::Date, &text),
        MYSQL_TYPE_TIME => scalar(Kind::Time, &text),
        MYSQL_TYPE_DATETIME => scalar(Kind::DateTime, &text),
        MYSQL_TYPE_TIMESTAMP => scalar(Kind::Timestamp, &format!("{text}Z")),
        _ => Value::Str(text.into()),
    }
}

/// The whole number `text`, which a `BIGINT UNSIGNED` may be too large for `Int`.
fn whole(text: &str) -> Value<'static> {
    text.parse().map_or_else(|_| scalar(Kind::Int128, text), Value::Int)
}

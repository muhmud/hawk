//! PostgreSQL, over version 3 of its protocol. Parameters and values go as text, so the
//! server finds the type of each parameter, and every type has a form to read.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use bytes::{BufMut, BytesMut};
use postgres_protocol::authentication::md5_hash;
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256, SCRAM_SHA_256};
use postgres_protocol::escape::escape_literal;
use postgres_protocol::message::backend::{ErrorResponseBody, Message};
use postgres_protocol::message::frontend;
use postgres_protocol::IsNull;

// What iterates over the parts of a message.
use fallible_iterator::FallibleIterator;

use super::{json, scalar, Address, Answer, Connection, Refused};
use crate::scalar::{Kind, Scalar};
use crate::value::Value;

/// The longest id that PostgreSQL takes.
const LONGEST_ID: usize = 199;

struct Postgres {
    stream: TcpStream,
    received: BytesMut,
    /// The state that the server last gave: `I`, `T` in a transaction, or `E` in one that
    /// has failed.
    state: u8,
}

pub(super) fn open(url: &str, timeout: Duration) -> Result<Box<dyn Connection>> {
    let address = super::address(url, 5432)?;
    let place = (address.host.as_str(), address.port)
        .to_socket_addrs()?
        .next()
        .context("the host has no address")?;
    let stream = TcpStream::connect_timeout(&place, timeout)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut postgres = Postgres {
        stream,
        received: BytesMut::new(),
        state: b'I',
    };
    postgres.log_in(&address)?;
    Ok(Box::new(postgres))
}

fn refused(body: &ErrorResponseBody) -> Result<anyhow::Error> {
    let (mut code, mut message) = (String::new(), String::new());
    let mut fields = body.fields();
    while let Some(field) = fields.next()? {
        let text = String::from_utf8_lossy(field.value_bytes()).into_owned();
        match field.type_() {
            b'C' => code = text,
            b'M' => message = text,
            b'D' => message = format!("{message}: {text}"),
            _ => {}
        }
    }
    Ok(anyhow!(Refused { code, message }))
}

impl Postgres {
    fn log_in(&mut self, address: &Address) -> Result<()> {
        let database = match address.database.is_empty() {
            true => &address.user,
            false => &address.database,
        };
        let parameters = [
            ("user", address.user.as_str()),
            ("database", database),
            ("application_name", "hawk"),
            ("client_encoding", "UTF8"),
            ("DateStyle", "ISO"),
            ("IntervalStyle", "iso_8601"),
            ("TimeZone", "UTC"),
        ];
        let mut out = BytesMut::new();
        frontend::startup_message(parameters, &mut out)?;
        self.stream.write_all(&out)?;
        let mut scram: Option<ScramSha256> = None;
        loop {
            let mut out = BytesMut::new();
            match self.next()? {
                Message::AuthenticationOk => {}
                Message::AuthenticationCleartextPassword => {
                    frontend::password_message(address.password.as_bytes(), &mut out)?;
                }
                Message::AuthenticationMd5Password(body) => {
                    let hash = md5_hash(address.user.as_bytes(), address.password.as_bytes(), body.salt());
                    frontend::password_message(hash.as_bytes(), &mut out)?;
                }
                Message::AuthenticationSasl(body) => {
                    let offered: Vec<String> = body.mechanisms().map(|name| Ok(name.to_string())).collect()?;
                    ensure!(
                        offered.iter().any(|name| name == SCRAM_SHA_256),
                        "the server asks for a login that hawk does not have: {}",
                        offered.join(", ")
                    );
                    let begun = ScramSha256::new(address.password.as_bytes(), ChannelBinding::unsupported());
                    frontend::sasl_initial_response(SCRAM_SHA_256, begun.message(), &mut out)?;
                    scram = Some(begun);
                }
                Message::AuthenticationSaslContinue(body) => {
                    let scram = scram.as_mut().context("the server's login is out of order")?;
                    scram.update(body.data())?;
                    frontend::sasl_response(scram.message(), &mut out)?;
                }
                Message::AuthenticationSaslFinal(body) => {
                    let scram = scram.as_mut().context("the server's login is out of order")?;
                    scram.finish(body.data())?;
                }
                Message::ErrorResponse(body) => return Err(refused(&body)?),
                Message::ReadyForQuery(_) => return Ok(()),
                Message::BackendKeyData(_) => {}
                _ => bail!("the server asks for a login that hawk does not have"),
            }
            self.stream.write_all(&out)?;
        }
    }

    /// The next message, but for what the server says on its own account.
    fn next(&mut self) -> Result<Message> {
        loop {
            match Message::parse(&mut self.received)? {
                Some(Message::NoticeResponse(_) | Message::ParameterStatus(_) | Message::NotificationResponse(_)) => {}
                Some(message) => return Ok(message),
                None => {
                    let mut bytes = [0; 64 << 10];
                    let count = match self.stream.read(&mut bytes) {
                        Ok(count) => count,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            bail!("the database did not answer in time")
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error.into()),
                    };
                    ensure!(count > 0, "the database closed the connection");
                    self.received.extend_from_slice(&bytes[..count]);
                }
            }
        }
    }
}

impl Connection for Postgres {
    fn run(&mut self, sql: &str, params: &[Value<'_>]) -> Result<Answer> {
        let mut out = BytesMut::new();
        frontend::parse("", sql, [], &mut out)?;
        let written = frontend::bind(
            "",
            "",
            [0],
            params,
            |value, out: &mut BytesMut| match parameter(value) {
                Some(text) => {
                    out.put_slice(text.as_bytes());
                    Ok(IsNull::No)
                }
                None => Ok(IsNull::Yes),
            },
            [0],
            &mut out,
        );
        written.map_err(|_| anyhow!("the parameters are too large"))?;
        frontend::describe(b'P', "", &mut out)?;
        frontend::execute("", 0, &mut out)?;
        frontend::sync(&mut out);
        self.stream.write_all(&out)?;
        let mut answer = Answer::default();
        let mut types = Vec::new();
        let mut error = None;
        loop {
            match self.next()? {
                Message::RowDescription(body) => {
                    let mut names = Vec::new();
                    let mut fields = body.fields();
                    while let Some(field) = fields.next()? {
                        names.push(field.name().to_string());
                        types.push(field.type_oid());
                    }
                    answer.columns = Some(names);
                }
                Message::DataRow(body) => {
                    let mut row = Vec::with_capacity(types.len());
                    let mut ranges = body.ranges();
                    while let Some(range) = ranges.next()? {
                        row.push(match range {
                            Some(range) => {
                                let text = std::str::from_utf8(&body.buffer()[range])?;
                                value(types[row.len()], text)
                            }
                            None => Value::Null,
                        });
                    }
                    answer.rows.push(&row)?;
                }
                Message::CommandComplete(body) => {
                    let count = body.tag()?.rsplit(' ').next().and_then(|count| count.parse().ok());
                    answer.changed = count.unwrap_or(0);
                }
                Message::ErrorResponse(body) => error = Some(refused(&body)?),
                Message::CopyInResponse(_) | Message::CopyOutResponse(_) => bail!("COPY is not supported"),
                Message::ReadyForQuery(body) => {
                    self.state = body.status();
                    break;
                }
                _ => {}
            }
        }
        answer.rows.finish()?;
        match error {
            Some(error) => Err(error),
            None => Ok(answer),
        }
    }

    fn spoiled(&self) -> bool {
        self.state == b'E'
    }

    fn begin(&self, id: &str) -> Result<String> {
        ensure!(
            id.len() <= LONGEST_ID,
            "the id of a prepared transaction has at most {LONGEST_ID} bytes"
        );
        Ok("BEGIN".to_string())
    }

    fn preparing(&self, id: &str) -> Result<Vec<String>> {
        Ok(vec![format!("PREPARE TRANSACTION {}", escape_literal(id))])
    }

    fn abandon(&self, _: &str) -> Result<Vec<String>> {
        Ok(vec!["ROLLBACK".to_string()])
    }

    fn settle(&self, id: &str, commit: bool) -> Result<String> {
        let verb = if commit { "COMMIT" } else { "ROLLBACK" };
        Ok(format!("{verb} PREPARED {}", escape_literal(id)))
    }

    /// 42704 is `undefined_object`.
    fn unknown(&self, code: &str) -> bool {
        code == "42704"
    }

    fn prepared(&mut self) -> Result<Vec<String>> {
        let answer = self.run(
            "SELECT gid FROM pg_prepared_xacts WHERE database = current_database() ORDER BY gid",
            &[],
        )?;
        let mut ids = Vec::new();
        answer.rows.visit(0, answer.rows.len(), &mut |row| {
            ids.push(row.get(0).text().into_owned())
        });
        Ok(ids)
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        let mut out = BytesMut::new();
        frontend::terminate(&mut out);
        let _ = self.stream.write_all(&out);
    }
}

/// `value` as the text of a parameter, or none for null.
fn parameter(value: &Value<'_>) -> Option<String> {
    Some(match value {
        Value::Null => return None,
        Value::Scalar(Scalar::Bytes(bytes)) => {
            let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("\\x{digits}")
        }
        Value::Array(_) | Value::Object(_) => crate::json::text(value),
        value => value.text().into_owned(),
    })
}

/// The value of `text`, which is of the type `oid`; see `pg_type.dat` of PostgreSQL.
fn value(oid: u32, text: &str) -> Value<'static> {
    let element = match oid {
        1000 => 16,
        1005 => 21,
        1007 => 23,
        1016 => 20,
        1021 => 700,
        1022 => 701,
        1231 => 1700,
        1009 | 1002 | 1014 | 1015 => 25,
        1115 => 1114,
        1182 => 1082,
        1183 => 1083,
        1185 => 1184,
        2951 => 2950,
        199 | 3807 => 114,
        _ => 0,
    };
    if element != 0 {
        return list(element, text).unwrap_or_else(|| Value::Str(text.to_string().into()));
    }
    let plain = || Value::Str(text.to_string().into());
    match oid {
        16 => Value::Bool(text == "t"),
        20 | 21 | 23 | 26 => text.parse().map_or_else(|_| plain(), Value::Int),
        700 | 701 => text.parse().map_or_else(|_| plain(), Value::Float),
        1700 => scalar(Kind::Decimal, text),
        17 => match bytes(text) {
            Some(bytes) => Value::Scalar(Scalar::Bytes(bytes)),
            None => plain(),
        },
        114 | 3802 => json(text),
        650 | 869 => scalar(Kind::Ip, text),
        1082 => scalar(Kind::Date, text),
        1083 => scalar(Kind::Time, text),
        1114 => scalar(Kind::DateTime, text),
        1184 => scalar(Kind::Timestamp, text),
        1186 => scalar(Kind::Duration, text),
        2950 => scalar(Kind::Uuid, text),
        _ => plain(),
    }
}

fn bytes(text: &str) -> Option<Vec<u8>> {
    let digits = text.strip_prefix("\\x")?;
    (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(digits.get(at..at + 2)?, 16).ok())
        .collect()
}

/// The list in `text`, an array as PostgreSQL writes it, e.g. `{1,NULL,"a \"b\""}`, whose
/// items are of the type `element`. None if it has bounds, as `[0:1]={1,2}` does.
fn list(element: u32, text: &str) -> Option<Value<'static>> {
    let mut chars = text.chars().peekable();
    let read = items(element, &mut chars)?;
    chars.next().is_none().then_some(read)
}

fn items(element: u32, chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<Value<'static>> {
    if chars.next()? != '{' {
        return None;
    }
    let mut items = Vec::new();
    if chars.peek() == Some(&'}') {
        chars.next();
        return Some(Value::Array(items.into()));
    }
    loop {
        match chars.peek()? {
            '{' => items.push(self::items(element, chars)?),
            '"' => {
                chars.next();
                let mut text = String::new();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => text.push(chars.next()?),
                        char => text.push(char),
                    }
                }
                items.push(value(element, &text));
            }
            _ => {
                let mut text = String::new();
                while let Some(char) = chars.next_if(|char| !matches!(char, ',' | '}')) {
                    text.push(char);
                }
                items.push(match text.as_str() {
                    "NULL" => Value::Null,
                    text => value(element, text),
                });
            }
        }
        match chars.next()? {
            ',' => {}
            '}' => return Some(Value::Array(items.into())),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_array_is_read_as_a_list() {
        let text = |text: &str| Value::Str(text.to_string().into());
        let array = |items: Vec<Value<'static>>| Value::Array(items.into());
        assert_eq!(
            value(1007, "{1,NULL,-3}"),
            array(vec![Value::Int(1), Value::Null, Value::Int(-3)])
        );
        assert_eq!(
            value(1009, r#"{a,"b,\"c\"","NULL"}"#),
            array(vec![text("a"), text("b,\"c\""), text("NULL")])
        );
        assert_eq!(
            value(1007, "{{1},{2}}"),
            array(vec![array(vec![Value::Int(1)]), array(vec![Value::Int(2)])])
        );
        assert_eq!(value(1007, "{}"), array(Vec::new()));
        assert_eq!(value(1007, "[0:1]={1,2}"), text("[0:1]={1,2}"));
    }
}

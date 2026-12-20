//! The network side of a hawk that serves stores over PostgreSQL's protocol. A task for
//! each connection reads its messages, sends each batch of them to a thread that answers it,
//! and writes the reply that thread makes. The thread is one of `readers`, or the one that
//! runs Lua, which takes it as `server::Event::Sql`. The answers are `script::sql`'s.
//!
//! Glossary:
//!   batch     the messages up to a query, a sync or a flush; see `sql`
//!   simple    a query sent as text alone, whose answer is text
//!   portal    a prepared statement with the values of its parameters, ready to run
//!   shape     the type of each column of some rows, and whether it is sent in its binary
//!             form
//!
//! NOTE: a connection sends its next batch once the reply to the one before is written,
//! so replies cannot overtake each other.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{bail, ensure, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::bind::Field;
use super::connection::Connection;
use super::{value, Type};
use crate::blocks::Blocks;
use crate::http::{Held, Sending, PATIENCE};
use crate::readers;
use crate::record::Record;
use crate::server::{self, Event};
use crate::value::Value;
use crate::wire::server::{Cancel, Token};

/// The version of PostgreSQL that clients are told, by which they choose the queries they
/// read the catalog with.
pub const VERSION: &str = "16.4";

/// The most bytes of a message.
const LARGEST: usize = 64 << 20;

/// The most bytes of the first message, and of a password.
const LARGEST_HELLO: usize = 16 << 10;

/// The bytes of rows that are written at once.
const PIECE: usize = 64 << 10;

/// The numbers that stand for a version in a connection's first message.
const ENCRYPT: u32 = 80_877_103;
const ENCRYPT_GSS: u32 = 80_877_104;
const CANCEL: u32 = 80_877_102;
const VERSION_3: u32 = 3 << 16;

/// The value of a setting that clients ask for.
pub fn setting(name: &str) -> Option<String> {
    let known = SETTINGS.iter().find(|(known, _)| known.eq_ignore_ascii_case(name));
    known.map(|(_, value)| value.to_string())
}

/// What clients are told as they connect is the first `TOLD` of these.
const SETTINGS: &[(&str, &str)] = &[
    ("server_version", VERSION),
    ("server_encoding", "UTF8"),
    ("client_encoding", "UTF8"),
    ("DateStyle", "ISO, MDY"),
    ("IntervalStyle", "postgres"),
    ("TimeZone", "UTC"),
    ("integer_datetimes", "on"),
    ("standard_conforming_strings", "on"),
    ("is_superuser", "off"),
    ("session_authorization", "hawk"),
    ("application_name", ""),
    ("server_version_num", "160004"),
    ("transaction_isolation", "serializable"),
    ("default_transaction_isolation", "serializable"),
    ("transaction_read_only", "off"),
    ("default_transaction_read_only", "off"),
    ("search_path", "public"),
    ("max_identifier_length", "63"),
    ("lc_collate", "C"),
    ("lc_ctype", "C"),
    ("statement_timeout", "0"),
    ("extra_float_digits", "1"),
    ("bytea_output", "hex"),
];

const TOLD: usize = 11;

pub enum Message {
    /// A simple query, which may be several statements.
    Query(String),
    Parse {
        name: String,
        sql: String,
        types: Vec<u32>,
    },
    Bind {
        portal: String,
        statement: String,
        /// Whether each parameter is in its binary form. One is for all of them, and none
        /// is for text.
        binary: Vec<bool>,
        values: Vec<Option<Vec<u8>>>,
        /// As `binary`, for the columns of the rows.
        results: Vec<bool>,
    },
    DescribeStatement(String),
    DescribePortal(String),
    /// Runs a portal, for at most so many rows unless that is 0.
    Execute(String, usize),
    CloseStatement(String),
    ClosePortal(String),
}

/// What ended a batch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ending {
    /// The connection began, with no messages.
    Hello,
    Query,
    Sync,
    Flush,
}

/// A batch for a thread that answers it.
pub struct Batch {
    /// The number of the server the client is connected to.
    pub server: usize,
    pub connection: Arc<Mutex<Connection>>,
    /// The store that the client asked for.
    pub database: Arc<str>,
    pub messages: Vec<Message>,
    pub ending: Ending,
    pub reply: Reply,
    _held: Held,
}

/// The type of each column, and whether it is sent in its binary form.
pub type Shape = Arc<[(Type, bool)]>;

/// A part of a reply.
enum Part {
    Bytes(Vec<u8>),
    /// Rows `start` to `start + count` of `rows`, which the connection's task writes out.
    Rows {
        rows: Arc<Blocks>,
        start: usize,
        count: usize,
        shape: Shape,
    },
}

/// The answer to a batch, kept until `send()`.
pub struct Reply {
    parts: Vec<Part>,
    pub cancel: Arc<Cancel>,
    out: oneshot::Sender<Vec<Part>>,
    _sending: Sending,
}

/// A place in a reply, from which `Reply::cut()` drops what was added since.
#[derive(Clone, Copy)]
pub struct Mark(usize, usize);

impl Reply {
    /// Gives the reply to the task that writes it. It is lost if the client has gone.
    pub fn send(self) {
        let _ = self.out.send(self.parts);
    }

    fn bytes(&mut self) -> &mut Vec<u8> {
        if !matches!(self.parts.last(), Some(Part::Bytes(_))) {
            self.parts.push(Part::Bytes(Vec::new()));
        }
        match self.parts.last_mut() {
            Some(Part::Bytes(bytes)) => bytes,
            _ => unreachable!("one was added"),
        }
    }

    pub fn mark(&self) -> Mark {
        match self.parts.last() {
            Some(Part::Bytes(bytes)) => Mark(self.parts.len(), bytes.len()),
            _ => Mark(self.parts.len(), 0),
        }
    }

    pub fn cut(&mut self, mark: Mark) {
        self.parts.truncate(mark.0);
        if let Some(Part::Bytes(bytes)) = self.parts.last_mut() {
            if mark.1 > 0 {
                bytes.truncate(mark.1);
            }
        }
    }

    /// Adds a message of `kind` whose body `fill` writes.
    fn message(&mut self, kind: u8, fill: impl FnOnce(&mut Vec<u8>)) {
        message(self.bytes(), kind, fill);
    }

    pub fn parsed(&mut self) {
        self.message(b'1', |_| {});
    }

    pub fn bound(&mut self) {
        self.message(b'2', |_| {});
    }

    pub fn closed(&mut self) {
        self.message(b'3', |_| {});
    }

    /// Says that a statement gives no rows.
    pub fn no_rows(&mut self) {
        self.message(b'n', |_| {});
    }

    /// Says that a portal has more rows than were asked for.
    pub fn suspended(&mut self) {
        self.message(b's', |_| {});
    }

    pub fn empty(&mut self) {
        self.message(b'I', |_| {});
    }

    pub fn parameters(&mut self, types: &[Type]) {
        self.message(b't', |out| {
            short(out, types.len());
            types
                .iter()
                .for_each(|kind| out.extend_from_slice(&kind.oid().to_be_bytes()));
        });
    }

    pub fn columns(&mut self, fields: &[Field], shape: &[(Type, bool)]) {
        self.message(b'T', |out| {
            short(out, fields.len());
            for (field, (kind, binary)) in fields.iter().zip(shape) {
                string(out, &field.name);
                // The table and the column it is from, which are not known.
                out.extend_from_slice(&[0; 6]);
                out.extend_from_slice(&kind.oid().to_be_bytes());
                out.extend_from_slice(&kind.size().to_be_bytes());
                out.extend_from_slice(&(-1i32).to_be_bytes());
                out.extend_from_slice(&i16::from(*binary).to_be_bytes());
            }
        });
    }

    pub fn row(&mut self, values: &[Value<'_>], shape: &[(Type, bool)]) -> Result<()> {
        row(
            self.bytes(),
            &values.iter().map(Value::borrowed).collect::<Vec<_>>(),
            shape,
        )
    }

    /// Adds `count` rows of `rows` from `start`.
    pub fn rows(&mut self, rows: &Arc<Blocks>, start: usize, count: usize, shape: &Shape) {
        if count > 0 {
            self.parts.push(Part::Rows {
                rows: rows.clone(),
                start,
                count,
                shape: shape.clone(),
            });
        }
    }

    /// Ends the answer to a statement, e.g. with the tag `SELECT 3`.
    pub fn complete(&mut self, tag: &str) {
        self.message(b'C', |out| string(out, tag));
    }

    pub fn fail(&mut self, code: &str, message: &str) {
        self.message(b'E', |out| report(out, "ERROR", code, message));
    }

    pub fn warn(&mut self, code: &str, message: &str) {
        self.message(b'N', |out| report(out, "WARNING", code, message));
    }

    /// Says that the connection waits for its next batch. `status` is `I` outside a
    /// transaction block, `T` in one, and `E` in one that has failed.
    pub fn ready(&mut self, status: u8) {
        self.message(b'Z', |out| out.push(status));
    }
}

fn message(out: &mut Vec<u8>, kind: u8, fill: impl FnOnce(&mut Vec<u8>)) {
    out.push(kind);
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    fill(out);
    let length = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&length.to_be_bytes());
}

fn short(out: &mut Vec<u8>, count: usize) {
    out.extend_from_slice(&(count as u16).to_be_bytes());
}

fn string(out: &mut Vec<u8>, text: &str) {
    out.extend(text.bytes().filter(|byte| *byte != 0));
    out.push(0);
}

fn report(out: &mut Vec<u8>, severity: &str, code: &str, message: &str) {
    for (kind, text) in [(b'S', severity), (b'V', severity), (b'C', code), (b'M', message)] {
        out.push(kind);
        string(out, text);
    }
    out.push(0);
}

/// Writes a row as a `DataRow` message.
fn row(out: &mut Vec<u8>, record: &dyn Record, shape: &[(Type, bool)]) -> Result<()> {
    let before = out.len();
    let mut result = Ok(());
    message(out, b'D', |out| {
        short(out, shape.len());
        for (at, (kind, binary)) in shape.iter().enumerate() {
            if result.is_ok() {
                result = value::field(out, &record.get(at), *kind, *binary);
            }
        }
    });
    if result.is_err() {
        out.truncate(before);
    }
    result
}

/// Listens on `address`, e.g. `postgres://:5432`, for server `number`, and gives where.
pub fn listen(number: usize, address: &str, token: Token) -> Result<SocketAddr> {
    let rest = address
        .strip_prefix("postgres://")
        .or_else(|| address.strip_prefix("postgresql://"))
        .unwrap_or(address)
        .trim_end_matches('/');
    ensure!(
        !rest.contains(['/', '@', '?']),
        "an address to serve is a host and a port, e.g. postgres://:5432; server:store(name, store) names a store"
    );
    let host = match rest.strip_prefix(':') {
        Some(port) => format!("127.0.0.1:{port}"),
        None if rest.contains(':') => rest.to_string(),
        None => format!("{rest}:5432"),
    };
    let failed = || format!("cannot listen on {address}");
    let bound = host
        .to_socket_addrs()
        .with_context(failed)?
        .next()
        .with_context(failed)?;
    crate::wire::local(&bound)?;
    crate::http::accept_on(number, &bound.to_string(), address, move |stream| {
        let token = token.clone();
        async move {
            // A connection that breaks or misbehaves is dropped.
            let _ = serve(number, token, stream).await;
        }
    })
}

/// What cancels the batch that each connection has running, by the two numbers the client
/// was given for it.
type Running = HashMap<(u32, u32), Arc<Mutex<Option<Arc<Cancel>>>>>;

fn running() -> std::sync::MutexGuard<'static, Running> {
    static RUNNING: OnceLock<Mutex<Running>> = OnceLock::new();
    let running = RUNNING.get_or_init(Mutex::default);
    running.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The connection's entry in `running()` until it ends.
struct Listed((u32, u32));

impl Drop for Listed {
    fn drop(&mut self) {
        running().remove(&self.0);
    }
}

/// Serves one connection until it ends.
async fn serve(number: usize, token: Token, stream: TcpStream) -> Result<()> {
    stream.set_nodelay(true)?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::with_capacity(PIECE, reader);
    let Some(settings) = timeout(PATIENCE, hello(&mut reader, &mut writer)).await?? else {
        return Ok(());
    };
    let expected = token.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_some();
    let mut out = Vec::new();
    if expected {
        message(&mut out, b'R', |out| out.extend_from_slice(&3u32.to_be_bytes()));
        writer.write_all(&out).await?;
        out.clear();
        let (kind, body) = timeout(PATIENCE, read(&mut reader, LARGEST_HELLO)).await??;
        let shown = text(&mut &body[..]);
        if kind != b'p' || !shown.is_ok_and(|shown| crate::wire::server::admitted(&token, &shown)) {
            message(&mut out, b'E', |out| {
                report(
                    out,
                    "FATAL",
                    "28P01",
                    "password authentication failed: it is the token of serve()",
                )
            });
            writer.write_all(&out).await?;
            return Ok(());
        }
    }
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let connection: Arc<Mutex<Connection>> = Arc::default();
    let secret = std::hash::RandomState::new().build_hasher().finish() as u32;
    let listed = Listed((id as u32, secret));
    let current = Arc::new(Mutex::new(None));
    running().insert(listed.0, current.clone());
    let name = |key: &str| settings.get(key).filter(|name| !name.is_empty()).cloned();
    let database: Arc<str> = name("database")
        .or_else(|| name("user"))
        .unwrap_or_default()
        .as_str()
        .into();
    let lua = crate::addresses::opened(number, &database).await;
    let ask = |messages, ending, held| {
        let (sender, receiver) = oneshot::channel();
        let cancel: Arc<Cancel> = Arc::default();
        *current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cancel.clone());
        let batch = Batch {
            server: number,
            connection: connection.clone(),
            database: database.clone(),
            messages,
            ending,
            reply: Reply {
                parts: Vec::new(),
                cancel,
                out: sender,
                _sending: Sending::counted(),
            },
            _held: held,
        };
        if let Some(batch) = readers::offer(batch) {
            lua.send(Event::Sql(Box::new(batch)));
        }
        receiver
    };
    message(&mut out, b'R', |out| out.extend_from_slice(&0u32.to_be_bytes()));
    for (name, value) in &SETTINGS[..TOLD] {
        message(&mut out, b'S', |out| {
            string(out, name);
            string(out, value);
        });
    }
    message(&mut out, b'K', |out| {
        out.extend_from_slice(&listed.0 .0.to_be_bytes());
        out.extend_from_slice(&listed.0 .1.to_be_bytes());
    });
    let parts = ask(Vec::new(), Ending::Hello, Held::default()).await?;
    // The answer to a hello is its refusal, if it has one.
    let refused = !matches!(&parts[..], [Part::Bytes(bytes)] if bytes.first() == Some(&b'Z'));
    if refused {
        out.clear();
    }
    write(&mut writer, out, parts).await?;
    if refused {
        return Ok(());
    }
    let served = async {
        loop {
            let mut held = Held::default();
            let Some((messages, ending)) = batch(&mut reader, &mut held).await? else {
                return Ok(());
            };
            if server::stopping() {
                let mut out = Vec::new();
                message(&mut out, b'E', |out| {
                    report(out, "FATAL", "57P01", "the server is stopping")
                });
                writer.write_all(&out).await?;
                return Ok(());
            }
            let parts = ask(messages, ending, held).await?;
            write(&mut writer, Vec::new(), parts).await?;
        }
    };
    let outcome: Result<()> = served.await;
    outcome
}

/// Reads the first messages of a connection, and gives the settings the client asks for,
/// e.g. its `database`. `None` for a connection that only cancels another's batch.
async fn hello(
    reader: &mut BufReader<OwnedReadHalf>,
    writer: &mut OwnedWriteHalf,
) -> Result<Option<HashMap<String, String>>> {
    loop {
        let length = reader.read_u32().await? as usize;
        ensure!((8..=LARGEST_HELLO).contains(&length), "a first message is not one");
        let mut body = vec![0; length - 4];
        reader.read_exact(&mut body).await?;
        let mut body = &body[..];
        match number(&mut body)? {
            // The connection goes on as it is.
            ENCRYPT | ENCRYPT_GSS => writer.write_all(b"N").await?,
            CANCEL => {
                let key = (number(&mut body)?, number(&mut body)?);
                let current = running().get(&key).cloned();
                if let Some(current) = current {
                    let current = current.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(cancel) = &*current {
                        cancel.cancel();
                    }
                }
                return Ok(None);
            }
            version if version >> 16 == VERSION_3 >> 16 => {
                let mut settings = HashMap::new();
                while body.len() > 1 {
                    let name = text(&mut body)?;
                    settings.insert(name, text(&mut body)?);
                }
                return Ok(Some(settings));
            }
            version => bail!("protocol version {version} is not known"),
        }
    }
}

async fn read(reader: &mut BufReader<OwnedReadHalf>, most: usize) -> Result<(u8, Vec<u8>)> {
    let kind = reader.read_u8().await?;
    let length = reader.read_u32().await? as usize;
    ensure!((4..=most).contains(&length), "a message is too long");
    let mut body = vec![0; length - 4];
    reader.read_exact(&mut body).await?;
    Ok((kind, body))
}

/// Reads the messages up to one that ends a batch. `None` once the client has gone.
async fn batch(reader: &mut BufReader<OwnedReadHalf>, held: &mut Held) -> Result<Option<(Vec<Message>, Ending)>> {
    let mut messages = Vec::new();
    loop {
        let (kind, body) = read(reader, LARGEST).await?;
        held.take(body.len())?;
        let body = &mut &body[..];
        match kind {
            b'Q' => {
                messages.push(Message::Query(text(body)?));
                return Ok(Some((messages, Ending::Query)));
            }
            b'S' => return Ok(Some((messages, Ending::Sync))),
            b'H' if messages.is_empty() => continue,
            b'H' => return Ok(Some((messages, Ending::Flush))),
            b'X' => return Ok(None),
            b'P' => {
                let (name, sql) = (text(body)?, text(body)?);
                let count = count(body)?;
                let types = (0..count).map(|_| number(body)).collect::<Result<_>>()?;
                messages.push(Message::Parse { name, sql, types });
            }
            b'B' => {
                let (portal, statement) = (text(body)?, text(body)?);
                let binary = formats(body)?;
                let count = count(body)?;
                let mut values = Vec::with_capacity(count);
                for _ in 0..count {
                    let length = number(body)? as i32;
                    values.push(match usize::try_from(length) {
                        Err(_) => None,
                        Ok(length) => {
                            let (value, rest) = body.split_at_checked(length).context("a message ends early")?;
                            *body = rest;
                            Some(value.to_vec())
                        }
                    });
                }
                messages.push(Message::Bind {
                    portal,
                    statement,
                    binary,
                    values,
                    results: formats(body)?,
                });
            }
            b'D' | b'C' => {
                let (of, rest) = body.split_first().context("a message ends early")?;
                *body = rest;
                let name = text(body)?;
                messages.push(match (kind, of) {
                    (b'D', b'S') => Message::DescribeStatement(name),
                    (b'D', b'P') => Message::DescribePortal(name),
                    (b'C', b'S') => Message::CloseStatement(name),
                    (b'C', b'P') => Message::ClosePortal(name),
                    _ => bail!("a message is not one"),
                });
            }
            b'E' => {
                let name = text(body)?;
                messages.push(Message::Execute(name, number(body)? as usize));
            }
            kind => bail!("a message of kind {kind} is not known"),
        }
    }
}

fn number(body: &mut &[u8]) -> Result<u32> {
    let (number, rest) = body.split_first_chunk::<4>().context("a message ends early")?;
    *body = rest;
    Ok(u32::from_be_bytes(*number))
}

fn count(body: &mut &[u8]) -> Result<usize> {
    let (count, rest) = body.split_first_chunk::<2>().context("a message ends early")?;
    *body = rest;
    Ok(usize::from(u16::from_be_bytes(*count)))
}

fn formats(body: &mut &[u8]) -> Result<Vec<bool>> {
    let count = count(body)?;
    (0..count).map(|_| Ok(self::count(body)? == 1)).collect()
}

fn text(body: &mut &[u8]) -> Result<String> {
    let end = body
        .iter()
        .position(|byte| *byte == 0)
        .context("a message ends early")?;
    let text = std::str::from_utf8(&body[..end])?.to_string();
    *body = &body[end + 1..];
    Ok(text)
}

async fn write_all(writer: &mut OwnedWriteHalf, bytes: &[u8]) -> Result<()> {
    for part in bytes.chunks(PIECE) {
        timeout(PATIENCE, writer.write_all(part)).await??;
    }
    Ok(())
}

/// Writes `out` and then `parts`, whose rows are made into messages a piece at a time.
async fn write(writer: &mut OwnedWriteHalf, mut out: Vec<u8>, parts: Vec<Part>) -> Result<()> {
    for part in parts {
        let (rows, mut start, count, shape) = match part {
            Part::Bytes(bytes) if out.is_empty() => {
                out = bytes;
                continue;
            }
            Part::Bytes(bytes) => {
                out.extend_from_slice(&bytes);
                continue;
            }
            Part::Rows {
                rows,
                start,
                count,
                shape,
            } => (rows, start, count, shape),
        };
        let end = start + count;
        while start < end {
            let (rows, shape) = (rows.clone(), shape.clone());
            let made = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, usize)> {
                let mut out = out;
                while start < end && out.len() < 4 * PIECE {
                    let count = (end - start).min(256);
                    let mut result = Ok(());
                    rows.visit(start, count, &mut |record| {
                        if result.is_ok() {
                            result = row(&mut out, record, &shape);
                        }
                    });
                    result?;
                    start += count;
                }
                Ok((out, start))
            });
            (out, start) = made.await??;
            if start < end {
                write_all(writer, &out).await?;
                out.clear();
            }
        }
    }
    write_all(writer, &out).await
}

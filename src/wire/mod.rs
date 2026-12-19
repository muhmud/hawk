//! The binary protocol between hawks: one serves a store, and others read it, write it
//! and run programs against it over one connection each.
//!
//! Glossary:
//!   peer      a hawk connected to one that serves
//!   frame     a message: `u32 length | u8 kind | u32 request id | u8 flags | payload`,
//!             where the length counts what follows it, and numbers are little-endian
//!   request   one frame from a peer, with an id it chooses; see `Request`
//!   reply     the frames that answer a request, with its id, the last marked `LAST`:
//!             `Values`, `Failed`, or `Columns` and then `Rows`
//!   captured  a local that a function sent to be run reads, by name
//!
//! Values are in the form of `codec::put()`.
//!
//! NOTE: the server runs a request whole, as one transaction, on the thread that runs
//! Lua. Nothing on that thread waits for a peer.

pub mod client;
pub mod server;

use std::net::{IpAddr, SocketAddr};

use anyhow::{anyhow, bail, ensure, Result};

use crate::record::{Layout, Row};
use crate::store::codec::{self, Reader};
use crate::store::Put;
use crate::value::Value;

/// What a connection's first payload starts with: the protocol and its version.
const MAGIC: &str = "hawk/1";

/// The most bytes of a frame after its length.
const LARGEST_FRAME: usize = 64 << 20;

/// The bytes of a frame between its length and its payload.
const HEAD: usize = 6;

/// The flag of the last frame of a reply.
const LAST: u8 = 1;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Hello = 1,
    Run,
    Get,
    Put,
    Delete,
    Values = 16,
    Columns,
    Rows,
    Failed,
}

impl Kind {
    fn of(byte: u8) -> Result<Kind> {
        use Kind::*;
        [Hello, Run, Get, Put, Delete, Values, Columns, Rows, Failed]
            .into_iter()
            .find(|kind| *kind as u8 == byte)
            .ok_or_else(|| anyhow!("no frame has the kind {byte}"))
    }
}

/// Begins a frame at the end of `out`, and gives where, for `end()`.
fn begin(out: &mut Vec<u8>, kind: Kind, id: u32) -> usize {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    out.push(kind as u8);
    out.extend_from_slice(&id.to_le_bytes());
    out.push(0);
    start
}

/// Ends the frame that begins at `start`, whose payload is the rest of `out`.
fn end(out: &mut [u8], start: usize, last: bool) -> Result<()> {
    let length = out.len() - start - 4;
    ensure!(
        length <= LARGEST_FRAME,
        "a message is larger than {} MB; send it in parts",
        LARGEST_FRAME >> 20
    );
    out[start..start + 4].copy_from_slice(&(length as u32).to_le_bytes());
    out[start + 4 + HEAD - 1] = if last { LAST } else { 0 };
    Ok(())
}

/// A frame as it is received, without its length.
struct Frame<'a> {
    kind: Kind,
    id: u32,
    last: bool,
    payload: &'a [u8],
}

impl<'a> Frame<'a> {
    fn read(bytes: &'a [u8]) -> Result<Frame<'a>> {
        let mut reader = Reader::new(bytes);
        Ok(Frame {
            kind: Kind::of(reader.byte()?)?,
            id: reader.u32()?,
            last: reader.byte()? & LAST != 0,
            payload: reader.rest(),
        })
    }
}

/// What a program is given: an argument, or a local it captured.
#[derive(Clone, Debug, PartialEq)]
pub enum Param {
    Value(Value<'static>),
    /// The server's table of this name.
    Table(String),
    /// The store that the connection opened.
    Store,
}

impl Param {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Param::Value(value) => {
                out.push(0);
                codec::put(out, value);
            }
            Param::Table(name) => {
                out.push(1);
                codec::text(out, name);
            }
            Param::Store => out.push(2),
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Param> {
        Ok(match reader.byte()? {
            0 => Param::Value(reader.value()?),
            1 => Param::Table(reader.text()?.to_string()),
            2 => Param::Store,
            tag => bail!("no parameter has the tag {tag}"),
        })
    }
}

/// A program for the server to run.
#[derive(Clone, Debug, PartialEq)]
pub enum Program {
    /// An expression or statements, which see the parameters as `...`.
    Text(String),
    /// A Lua function, e.g. `function(lo) return orders:get(lo) end`, with the locals it
    /// captured.
    Function(String, Vec<(String, Param)>),
}

/// What a peer asks for. `table` is the name of a table of the store.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Opens the store that the rest of the connection's requests are for. The server
    /// checks `token` before anything else is read.
    Hello {
        token: String,
        store: String,
    },
    Run {
        program: Program,
        params: Vec<Param>,
    },
    /// Replies with the row whose key is `key`, or null.
    Get {
        table: String,
        key: Value<'static>,
    },
    /// Writes `rows`. Replies with the row as stored if it is `one`, and otherwise with
    /// how many there were.
    Put {
        table: String,
        put: Put,
        one: bool,
        rows: Vec<Value<'static>>,
    },
    /// Replies with whether there was a row to delete.
    Delete {
        table: String,
        key: Value<'static>,
    },
}

impl Request {
    /// The frame of the request, numbered `id`.
    fn frame(&self, id: u32) -> Result<Vec<u8>> {
        let kind = match self {
            Request::Hello { .. } => Kind::Hello,
            Request::Run { .. } => Kind::Run,
            Request::Get { .. } => Kind::Get,
            Request::Put { .. } => Kind::Put,
            Request::Delete { .. } => Kind::Delete,
        };
        let mut out = Vec::new();
        let start = begin(&mut out, kind, id);
        match self {
            Request::Hello { token, store } => {
                codec::text(&mut out, MAGIC);
                codec::text(&mut out, token);
                codec::text(&mut out, store);
            }
            Request::Run { program, params } => {
                match program {
                    Program::Text(text) => {
                        out.push(0);
                        codec::text(&mut out, text);
                    }
                    Program::Function(text, captured) => {
                        out.push(1);
                        codec::text(&mut out, text);
                        codec::varint(&mut out, captured.len() as u64);
                        for (name, value) in captured {
                            codec::text(&mut out, name);
                            value.put(&mut out);
                        }
                    }
                }
                codec::varint(&mut out, params.len() as u64);
                params.iter().for_each(|param| param.put(&mut out));
            }
            Request::Get { table, key } | Request::Delete { table, key } => {
                codec::text(&mut out, table);
                codec::put(&mut out, key);
            }
            Request::Put { table, put, one, rows } => {
                codec::text(&mut out, table);
                out.push(match put {
                    Put::Insert => 0,
                    Put::Upsert => 1,
                    Put::Update => 2,
                    Put::Replay => unreachable!("only a store replays"),
                });
                out.push(*one as u8);
                codec::varint(&mut out, rows.len() as u64);
                rows.iter().for_each(|row| codec::put(&mut out, row));
            }
        }
        end(&mut out, start, true)?;
        Ok(out)
    }

    fn read(frame: &Frame<'_>) -> Result<Request> {
        let mut reader = Reader::new(frame.payload);
        let reader = &mut reader;
        let request = match frame.kind {
            Kind::Hello => {
                let magic = reader.text()?;
                ensure!(
                    magic == MAGIC,
                    "the server speaks {MAGIC}; run the same version of hawk on both sides"
                );
                Request::Hello {
                    token: reader.text()?.to_string(),
                    store: reader.text()?.to_string(),
                }
            }
            Kind::Run => {
                let program = match reader.byte()? {
                    0 => Program::Text(reader.text()?.to_string()),
                    1 => {
                        let text = reader.text()?.to_string();
                        let captured = (0..reader.count()?)
                            .map(|_| Ok((reader.text()?.to_string(), Param::read(reader)?)))
                            .collect::<Result<_>>()?;
                        Program::Function(text, captured)
                    }
                    tag => bail!("no program has the tag {tag}"),
                };
                let params = (0..reader.count()?)
                    .map(|_| Param::read(reader))
                    .collect::<Result<_>>()?;
                Request::Run { program, params }
            }
            Kind::Get => Request::Get {
                table: reader.text()?.to_string(),
                key: reader.value()?,
            },
            Kind::Delete => Request::Delete {
                table: reader.text()?.to_string(),
                key: reader.value()?,
            },
            Kind::Put => Request::Put {
                table: reader.text()?.to_string(),
                put: match reader.byte()? {
                    0 => Put::Insert,
                    1 => Put::Upsert,
                    2 => Put::Update,
                    tag => bail!("no write has the tag {tag}"),
                },
                one: reader.byte()? != 0,
                rows: (0..reader.count()?).map(|_| reader.value()).collect::<Result<_>>()?,
            },
            kind => bail!("{kind:?} is not a request"),
        };
        ensure!(reader.rest().is_empty(), "a request has bytes after its end");
        Ok(request)
    }
}

/// Writes the payload of `Columns`, from which `read_layout()` makes the layout again.
fn put_layout(out: &mut Vec<u8>, layout: &Layout) {
    match layout.columns() {
        None if layout.names_in_records() => out.push(1),
        None => out.push(0),
        Some(columns) => {
            out.push(2);
            codec::varint(out, columns.len() as u64);
            for name in columns {
                match name {
                    Some(name) => codec::put(out, &Value::Str(name.as_str().into())),
                    None => codec::put(out, &Value::Null),
                }
            }
        }
    }
}

fn read_layout(reader: &mut Reader<'_>) -> Result<Layout> {
    Ok(match reader.byte()? {
        0 => Layout::unknown(),
        1 => Layout::in_records(),
        2 => {
            let columns = (0..reader.count()?).map(|_| match reader.value()? {
                Value::Str(name) => Ok(Some(name.into_owned())),
                _ => Ok(None),
            });
            Layout::new(columns.collect::<Result<_>>()?)
        }
        tag => bail!("no layout has the tag {tag}"),
    })
}

/// Writes one row of `Rows`: a value if rows name their own fields, and otherwise the
/// number of its fields and then each.
fn put_row(out: &mut Vec<u8>, row: Row<'_>) {
    if row.layout.names_in_records() {
        return codec::put(out, &row.fields());
    }
    codec::varint(out, row.record.len() as u64);
    (0..row.record.len()).for_each(|position| codec::put(out, &row.at(position).infer()));
}

/// The host and port of an address such as `hawk://:7070`, where no host is this
/// machine, and the store named after it, e.g. `shop` in `hawk://:7070/shop`.
fn address(url: &str) -> Result<(String, &str)> {
    let Some(rest) = url.strip_prefix("hawk://") else {
        bail!("\"{url}\" is not an address such as hawk://:7070/shop");
    };
    let (host, store) = rest.split_once('/').unwrap_or((rest, ""));
    Ok(match host.strip_prefix(':') {
        Some(port) => (format!("127.0.0.1:{port}"), store),
        None => (host.to_string(), store),
    })
}

/// Fails unless `address` is this machine's own, as the protocol is not encrypted.
fn local(address: &SocketAddr) -> Result<()> {
    let own = match address.ip() {
        IpAddr::V4(ip) => ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_loopback(),
    };
    ensure!(
        own,
        "{address} is not on this machine, and hawk:// is not encrypted; reach it through a tunnel, e.g. ssh -L"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests() -> Vec<Request> {
        let row = || Value::Object(vec![("id".to_string(), Value::Int(1)), ("note".to_string(), Value::Null)].into());
        vec![
            Request::Hello {
                token: "secret".to_string(),
                store: "shop".to_string(),
            },
            Request::Run {
                program: Program::Text("orders:get(...)".to_string()),
                params: vec![Param::Value(Value::Float(1.5)), Param::Table("orders".to_string())],
            },
            Request::Run {
                program: Program::Function("function() end".to_string(), vec![("shop".to_string(), Param::Store)]),
                params: Vec::new(),
            },
            Request::Get {
                table: "orders".to_string(),
                key: Value::Array(vec![Value::Int(1), Value::Str("a".into())].into()),
            },
            Request::Put {
                table: "orders".to_string(),
                put: Put::Update,
                one: true,
                rows: vec![row()],
            },
            Request::Put {
                table: "orders".to_string(),
                put: Put::Insert,
                one: false,
                rows: vec![row(), row()],
            },
            Request::Delete {
                table: "orders".to_string(),
                key: Value::Bool(true),
            },
        ]
    }

    #[test]
    fn a_request_is_read_as_it_was_written() {
        for (id, request) in requests().into_iter().enumerate() {
            let bytes = request.frame(id as u32).unwrap();
            assert_eq!(
                u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize,
                bytes.len() - 4
            );
            let frame = Frame::read(&bytes[4..]).unwrap();
            assert_eq!((frame.id, frame.last), (id as u32, true));
            assert_eq!(Request::read(&frame).unwrap(), request);
        }
    }

    /// Bytes cut short or changed fail, or are some other request, and never panic.
    #[test]
    fn damaged_requests_are_refused() {
        for request in requests() {
            let bytes = request.frame(1).unwrap().split_off(4);
            for cut in 0..bytes.len() {
                let read = Frame::read(&bytes[..cut]).and_then(|frame| Request::read(&frame));
                assert!(read.is_err(), "{request:?} cut at {cut}");
            }
            for at in 0..bytes.len() {
                for byte in [0, 1, 7, 0x7f, 0xff] {
                    let mut changed = bytes.clone();
                    changed[at] = byte;
                    let _ = Frame::read(&changed).and_then(|frame| Request::read(&frame));
                }
            }
        }
    }

    #[test]
    fn an_address_names_a_store() {
        assert_eq!(
            address("hawk://:7070/shop").unwrap(),
            ("127.0.0.1:7070".to_string(), "shop")
        );
        assert_eq!(address("hawk://localhost:1").unwrap(), ("localhost:1".to_string(), ""));
        assert!(address("http://:7070").is_err());
        assert!(local(&"127.0.0.1:1".parse().unwrap()).is_ok());
        assert!(local(&"0.0.0.0:1".parse().unwrap()).is_err());
    }
}

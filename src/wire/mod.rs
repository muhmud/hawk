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
//!   piece     the payload of a `Rows` frame, a part of a packed block; see `blocks`. The
//!             last piece of a block is marked `WHOLE`
//!   window    how many bytes of pieces the server may send before the peer says, with a
//!             `More` frame, that it has read some. All the requests of a connection
//!             share it, and only pieces marked `COUNTED` take from it
//!   captured  a local that a function sent to be run reads, by name
//!   texts     the programs' texts that both ends of a connection hold, so that each is
//!             sent once; see `Texts`
//!   feed      the reply to `Follow` or `Mirror`, which goes on as the store takes commits;
//!             see `follow` and `mirror`
//!   cancel    a frame with no payload and no reply, whose id is that of the request to
//!             stop. That request still has its own reply
//!
//! Values are in the form of `codec::put()`.
//!
//! A peer may send requests before the replies to others come. The server runs those of
//! one connection in the order they were sent, and one that fails does not stop the next.
//!
//! NOTE: the server runs a request whole, as one transaction, on the thread that runs
//! Lua, or for some that only read, on one of `readers`. Nothing on those threads waits for a
//! peer.

pub mod client;
pub mod follow;
pub mod line;
pub mod mirror;
pub mod server;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Result};

use crate::blocks::Blocks;
use crate::record::Layout;
use crate::store::codec::{self, Reader};
use crate::store::mirror::Claim;
use crate::store::Put;
use crate::value::Value;

/// What a connection's first payload starts with: the protocol and its version.
const MAGIC: &str = "hawk/6";

/// The most bytes of a frame after its length.
const LARGEST_FRAME: usize = 64 << 20;

/// The bytes of a frame between its length and its payload.
const HEAD: usize = 6;

/// The most requests of one connection that the server holds. It reads the next frame
/// once the reply to one is sent, so a peer has one fewer in flight, and its cancels are
/// always read.
const MOST_WAITING: usize = 64;

/// The most texts in `Texts`, and the most bytes of one it holds.
const MOST_TEXTS: usize = 128;
const LARGEST_TEXT: usize = 16 << 10;

/// The flag of the last frame of a reply.
const LAST: u8 = 1;

/// The flags of a piece; see the glossary.
const WHOLE: u8 = 2;
const COUNTED: u8 = 4;

/// The bytes of the window, and the most of a piece.
const WINDOW: usize = 1 << 20;
const PIECE: usize = 64 << 10;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Hello = 1,
    Run,
    Get,
    Put,
    Delete,
    Cancel,
    More,
    Follow,
    Handled,
    Reader,
    Mirror,
    Kept,
    Promise,
    Promote,
    Settle,
    Prepared,
    Lsn,
    Values = 32,
    Columns,
    Rows,
    Failed,
    Log,
}

impl Kind {
    fn of(byte: u8) -> Result<Kind> {
        use Kind::*;
        [
            Hello, Run, Get, Put, Delete, Cancel, More, Follow, Handled, Reader, Mirror, Kept, Promise, Promote,
            Settle, Prepared, Lsn, Values, Columns, Rows, Failed, Log,
        ]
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
fn end(out: &mut [u8], start: usize, flags: u8) -> Result<()> {
    let length = out.len() - start - 4;
    ensure!(
        length <= LARGEST_FRAME,
        "a message is larger than {} MB; send it in parts",
        LARGEST_FRAME >> 20
    );
    out[start..start + 4].copy_from_slice(&(length as u32).to_le_bytes());
    out[start + 4 + HEAD - 1] = flags;
    Ok(())
}

/// A frame as it is received, without its length.
struct Frame<'a> {
    kind: Kind,
    id: u32,
    flags: u8,
    payload: &'a [u8],
}

impl<'a> Frame<'a> {
    fn read(bytes: &'a [u8]) -> Result<Frame<'a>> {
        let mut reader = Reader::new(bytes);
        Ok(Frame {
            kind: Kind::of(reader.byte()?)?,
            id: reader.u32()?,
            flags: reader.byte()?,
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

/// The texts of programs that a connection has sent. Each end has its own, and adds a
/// text as its frame is sent or read, so both always hold the same ones at the same
/// places. Once there are `MOST_TEXTS`, the next takes the place of the oldest.
///
/// NOTE: an end that misses a frame with a text would take a later place for another
/// program, so the connection has to end there.
#[derive(Default)]
struct Texts {
    held: Vec<Arc<str>>,
    /// Where the next text goes once all the places are taken.
    oldest: usize,
    places: HashMap<Arc<str>, usize>,
}

impl Texts {
    /// Whether sending `text` adds it.
    fn adds(&self, text: &str) -> bool {
        text.len() <= LARGEST_TEXT && !self.places.contains_key(text)
    }

    fn add(&mut self, text: Arc<str>) {
        let place = match self.held.len() < MOST_TEXTS {
            true => {
                self.held.push(text.clone());
                self.held.len() - 1
            }
            false => {
                let place = self.oldest;
                self.oldest = (place + 1) % MOST_TEXTS;
                let replaced = std::mem::replace(&mut self.held[place], text.clone());
                self.places.remove(&replaced);
                place
            }
        };
        self.places.insert(text, place);
    }

    /// Writes `text`, or its place if it is held. `add()` follows once the frame is
    /// whole, if `adds()` says so.
    fn put(&self, out: &mut Vec<u8>, text: &str) {
        match self.places.get(text) {
            Some(place) => {
                out.push(2);
                codec::varint(out, *place as u64);
            }
            None => {
                out.push(self.adds(text) as u8);
                codec::text(out, text);
            }
        }
    }

    fn read(&mut self, reader: &mut Reader<'_>) -> Result<Arc<str>> {
        match reader.byte()? {
            0 => Ok(reader.text()?.into()),
            1 => {
                let text: Arc<str> = reader.text()?.into();
                ensure!(self.adds(&text), "a text to hold is too large, or is held");
                self.add(text.clone());
                Ok(text)
            }
            2 => {
                let place = reader.varint()? as usize;
                self.held
                    .get(place)
                    .cloned()
                    .ok_or_else(|| anyhow!("no text is held at {place}"))
            }
            tag => bail!("no text has the tag {tag}"),
        }
    }
}

/// A program for the server to run.
#[derive(Clone, Debug, PartialEq)]
pub enum Program {
    /// An expression or statements, which see the parameters as `...`.
    Text(Arc<str>),
    /// A Lua function, e.g. `function(lo) return orders:get(lo) end`, with the locals it
    /// captured.
    Function(Arc<str>, Vec<(String, Param)>),
}

impl Program {
    pub fn text(&self) -> &Arc<str> {
        match self {
            Program::Text(text) | Program::Function(text, _) => text,
        }
    }
}

/// What a peer asks for. `table` is the name of a table of the store.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Opens the store that the rest of the connection's requests are for. The server
    /// checks `token` before anything else is read.
    Hello {
        token: String,
        store: String,
        /// Whether the server compresses rows.
        compress: bool,
    },
    /// Replies with what the program returns. It may write only with `writes`, which
    /// `prepare` needs. With `prepare`, what it writes is prepared by that id; see
    /// `store::prepared`.
    Run {
        program: Program,
        params: Vec<Param>,
        prepare: Option<String>,
        writes: bool,
    },
    /// Commits the transaction prepared as `id`, or rolls it back. Replies with whether there
    /// was one.
    Settle { id: String, commit: bool },
    /// Replies with the transactions that are prepared, each an object.
    Prepared,
    /// Replies with the row whose key is `key`, or null.
    Get { table: String, key: Value<'static> },
    /// Writes `rows`. Replies with the row as stored if it is `one`, and otherwise with
    /// how many there were.
    Put {
        table: String,
        put: Put,
        one: bool,
        rows: Vec<Value<'static>>,
    },
    /// Replies with a feed of the store's log from LSN `from`, or if there is none, from
    /// the position of the reader `reader`. With `once`, it ends with the last commit.
    /// With tables in `base`, its first record is their rows as inserts, and the log
    /// follows from the commit after that; see `Store::feed_with_base()`.
    Follow {
        reader: String,
        from: Option<u64>,
        once: bool,
        base: Vec<String>,
    },
    /// Replies with the position of the reader `name`, or null, after moving it to `seek`
    /// if that is given.
    Reader { name: String, seek: Option<u64> },
    /// Replies with a feed for the mirror `name`, which has `claim`.
    Mirror { name: String, claim: Claim },
    /// Replies with what the store is and has, after it promises `term` if that is given;
    /// see `mirror::Peer`.
    Promise { term: Option<u64> },
    /// Promotes the mirror, whose fellow mirrors are at `others`. Replies with its term.
    Promote { others: Vec<String>, force: bool },
    /// Replies with whether there was a row to delete.
    Delete { table: String, key: Value<'static> },
    /// Replies with the LSN of the store's last commit, once that commit may be shown.
    Lsn,
}

impl Request {
    /// Whether the reply can show a row of the store. A feed gives only what is confirmed.
    pub fn shows(&self) -> bool {
        !matches!(
            self,
            Request::Hello { .. }
                | Request::Follow { .. }
                | Request::Reader { .. }
                | Request::Mirror { .. }
                | Request::Promise { .. }
                | Request::Promote { .. }
        )
    }

    /// The frame of the request, numbered `id`, for the connection whose texts are
    /// `texts`. The connection must then send it.
    fn frame(&self, id: u32, texts: &mut Texts) -> Result<Vec<u8>> {
        let kind = match self {
            Request::Hello { .. } => Kind::Hello,
            Request::Run { .. } => Kind::Run,
            Request::Get { .. } => Kind::Get,
            Request::Put { .. } => Kind::Put,
            Request::Delete { .. } => Kind::Delete,
            Request::Follow { .. } => Kind::Follow,
            Request::Reader { .. } => Kind::Reader,
            Request::Mirror { .. } => Kind::Mirror,
            Request::Promise { .. } => Kind::Promise,
            Request::Promote { .. } => Kind::Promote,
            Request::Settle { .. } => Kind::Settle,
            Request::Prepared => Kind::Prepared,
            Request::Lsn => Kind::Lsn,
        };
        let mut out = Vec::new();
        let start = begin(&mut out, kind, id);
        match self {
            Request::Hello { token, store, compress } => {
                codec::text(&mut out, MAGIC);
                codec::text(&mut out, token);
                codec::text(&mut out, store);
                out.push(*compress as u8);
            }
            Request::Run {
                program,
                params,
                prepare,
                writes,
            } => {
                codec::text(&mut out, prepare.as_deref().unwrap_or(""));
                out.push(*writes as u8);
                match program {
                    Program::Text(text) => {
                        out.push(0);
                        texts.put(&mut out, text);
                    }
                    Program::Function(text, captured) => {
                        out.push(1);
                        texts.put(&mut out, text);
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
            Request::Follow {
                reader,
                from,
                once,
                base,
            } => {
                codec::text(&mut out, reader);
                put_lsn(&mut out, *from);
                out.push(*once as u8);
                codec::varint(&mut out, base.len() as u64);
                base.iter().for_each(|table| codec::text(&mut out, table));
            }
            Request::Reader { name, seek } => {
                codec::text(&mut out, name);
                put_lsn(&mut out, *seek);
            }
            Request::Mirror { name, claim } => {
                codec::text(&mut out, name);
                claim.put(&mut out);
            }
            Request::Promise { term } => put_lsn(&mut out, *term),
            Request::Settle { id, commit } => {
                codec::text(&mut out, id);
                out.push(*commit as u8);
            }
            Request::Prepared | Request::Lsn => {}
            Request::Promote { others, force } => {
                out.push(*force as u8);
                codec::varint(&mut out, others.len() as u64);
                others.iter().for_each(|other| codec::text(&mut out, other));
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
        end(&mut out, start, LAST)?;
        if let Request::Run { program, .. } = self {
            if texts.adds(program.text()) {
                texts.add(program.text().clone());
            }
        }
        Ok(out)
    }

    fn read(frame: &Frame<'_>, texts: &mut Texts) -> Result<Request> {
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
                    compress: reader.byte()? != 0,
                }
            }
            Kind::Run => {
                let prepare = Some(reader.text()?.to_string()).filter(|id| !id.is_empty());
                let writes = reader.byte()? != 0;
                ensure!(writes || prepare.is_none(), "a prepared program writes");
                let program = match reader.byte()? {
                    0 => Program::Text(texts.read(reader)?),
                    1 => {
                        let text = texts.read(reader)?;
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
                Request::Run {
                    program,
                    params,
                    prepare,
                    writes,
                }
            }
            Kind::Follow => Request::Follow {
                reader: reader.text()?.to_string(),
                from: read_lsn(reader)?,
                once: reader.byte()? != 0,
                base: (0..reader.count()?)
                    .map(|_| Ok(reader.text()?.to_string()))
                    .collect::<Result<_>>()?,
            },
            Kind::Reader => Request::Reader {
                name: reader.text()?.to_string(),
                seek: read_lsn(reader)?,
            },
            Kind::Mirror => Request::Mirror {
                name: reader.text()?.to_string(),
                claim: Claim::read(reader)?,
            },
            Kind::Promise => Request::Promise {
                term: read_lsn(reader)?,
            },
            Kind::Promote => Request::Promote {
                force: reader.byte()? != 0,
                others: (0..reader.count()?)
                    .map(|_| Ok(reader.text()?.to_string()))
                    .collect::<Result<_>>()?,
            },
            Kind::Settle => Request::Settle {
                id: reader.text()?.to_string(),
                commit: reader.byte()? != 0,
            },
            Kind::Prepared => Request::Prepared,
            Kind::Lsn => Request::Lsn,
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

fn put_lsn(out: &mut Vec<u8>, lsn: Option<u64>) {
    out.push(lsn.is_some() as u8);
    codec::varint(out, lsn.unwrap_or(0));
}

fn read_lsn(reader: &mut Reader<'_>) -> Result<Option<u64>> {
    let given = reader.byte()? != 0;
    let lsn = reader.varint()?;
    Ok(given.then_some(lsn))
}

/// The frame that says that the follower of feed `id` has handled the log up to `lsn`.
fn handled(id: u32, lsn: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let start = begin(&mut out, Kind::Handled, id);
    out.extend_from_slice(&lsn.to_le_bytes());
    end(&mut out, start, LAST).expect("a number is short");
    out
}

/// The frame that says that the mirror of feed `id` has the log on disk up to `logged`,
/// and has applied it up to `applied`.
fn kept(id: u32, logged: u64, applied: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let start = begin(&mut out, Kind::Kept, id);
    out.extend_from_slice(&logged.to_le_bytes());
    out.extend_from_slice(&applied.to_le_bytes());
    end(&mut out, start, LAST).expect("two numbers are short");
    out
}

/// The frame that cancels the request numbered `id`.
fn cancel(id: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let start = begin(&mut out, Kind::Cancel, id);
    end(&mut out, start, LAST).expect("a cancel is short");
    out
}

/// The frame that gives the server `count` more bytes of the window.
fn more(count: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let start = begin(&mut out, Kind::More, 0);
    out.extend_from_slice(&(count as u32).to_le_bytes());
    end(&mut out, start, LAST).expect("a number is short");
    out
}

/// The most bytes of a packed block, far past where `Blocks` ends one.
const LARGEST_BLOCK: usize = 1 << 30;

/// What a server that cannot take a request now says. A follower tries again after them.
const BUSY: &str = "the server is busy";
const STOPPING: &str = "the server is stopping";

/// The bytes past which a packed block is compressed, if the peer asks for it.
const COMPRESSED: usize = 1 << 10;

/// Block `place` of `blocks`, as the pieces of a block carry it.
fn pack(blocks: &Blocks, place: usize, compress: bool) -> Result<Vec<u8>> {
    deflate(&blocks.packed(place)?, compress)
}

/// `packed` after a byte that says if it is compressed.
fn deflate(packed: &[u8], compress: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match compress && packed.len() > COMPRESSED {
        true => {
            out.push(1);
            codec::varint(&mut out, packed.len() as u64);
            out.extend_from_slice(&zstd::bulk::compress(packed, 1)?);
        }
        false => {
            out.reserve(packed.len() + 1);
            out.push(0);
            out.extend_from_slice(packed);
        }
    }
    Ok(out)
}

/// Adds the block that `pack()` gave as `bytes` to `blocks`.
fn unpack(blocks: &mut Blocks, bytes: &[u8]) -> Result<()> {
    match bytes.split_first() {
        Some((0, packed)) => blocks.push_packed(packed),
        _ => blocks.push_packed(&inflate(bytes)?),
    }
}

/// The bytes that `deflate()` was given.
fn inflate(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut reader = Reader::new(bytes);
    match reader.byte()? {
        0 => Ok(reader.rest().to_vec()),
        _ => {
            let length = reader.varint()? as usize;
            ensure!(length <= LARGEST_BLOCK, "a block is too large");
            Ok(zstd::bulk::decompress(reader.rest(), length)?)
        }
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

/// Fails unless `address` is this machine's own, as neither hawk's protocol nor PostgreSQL's is
/// encrypted.
pub(crate) fn local(address: &SocketAddr) -> Result<()> {
    let own = match address.ip() {
        IpAddr::V4(ip) => ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_loopback(),
    };
    ensure!(
        own,
        "{address} is not on this machine, and what it serves is not encrypted; reach it through a tunnel, e.g. ssh -L"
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
                compress: true,
            },
            Request::Run {
                program: Program::Text("orders:get(...)".into()),
                params: vec![Param::Value(Value::Float(1.5)), Param::Table("orders".to_string())],
                prepare: Some("a-1".to_string()),
                writes: true,
            },
            Request::Run {
                program: Program::Function("function() end".into(), vec![("shop".to_string(), Param::Store)]),
                params: Vec::new(),
                prepare: None,
                writes: false,
            },
            Request::Settle {
                id: "a-1".to_string(),
                commit: true,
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
            let bytes = request.frame(id as u32, &mut Texts::default()).unwrap();
            assert_eq!(
                u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize,
                bytes.len() - 4
            );
            let frame = Frame::read(&bytes[4..]).unwrap();
            assert_eq!((frame.id, frame.flags), (id as u32, LAST));
            assert_eq!(Request::read(&frame, &mut Texts::default()).unwrap(), request);
        }
    }

    /// Bytes cut short or changed fail, or are some other request, and never panic.
    #[test]
    fn damaged_requests_are_refused() {
        for request in requests() {
            let bytes = request.frame(1, &mut Texts::default()).unwrap().split_off(4);
            for cut in 0..bytes.len() {
                let read = Frame::read(&bytes[..cut]).and_then(|frame| Request::read(&frame, &mut Texts::default()));
                assert!(read.is_err(), "{request:?} cut at {cut}");
            }
            for at in 0..bytes.len() {
                for byte in [0, 1, 7, 0x7f, 0xff] {
                    let mut changed = bytes.clone();
                    changed[at] = byte;
                    let _ = Frame::read(&changed).and_then(|frame| Request::read(&frame, &mut Texts::default()));
                }
            }
        }
    }

    /// Both ends go on agreeing on each program past the number of texts they hold, and
    /// a text that is held is not sent again.
    #[test]
    fn a_text_is_sent_once() {
        let (mut sending, mut reading) = (Texts::default(), Texts::default());
        let mut sent = |text: &str| {
            let request = Request::Run {
                program: Program::Text(text.into()),
                params: Vec::new(),
                prepare: None,
                writes: false,
            };
            let bytes = request.frame(1, &mut sending).unwrap();
            let read = Request::read(&Frame::read(&bytes[4..]).unwrap(), &mut reading).unwrap();
            assert_eq!(read, request);
            bytes.len()
        };
        let long = |n: usize| format!("{n}{}", " ".repeat(100));
        for round in 0..3 {
            for n in 0..MOST_TEXTS + 50 {
                assert!(sent(&long(n)) > 100, "{round} {n}");
                assert!(sent(&long(n)) < 20);
                assert!(sent(&long(n.saturating_sub(MOST_TEXTS - 1))) < 20);
            }
        }
        let large = "x".repeat(LARGEST_TEXT + 1);
        assert!(sent(&large) > LARGEST_TEXT && sent(&large) > LARGEST_TEXT);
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

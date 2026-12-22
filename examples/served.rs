//! sysbench's OLTP statements, sent by the same loop to each server over its own protocol; see
//! `bench/served/README.md`.
//!
//!   served SYSTEM URL WORKLOAD CLIENTS SECONDS
//!
//! Each client is a thread with a connection, which sends an event and waits for its answer. A
//! system is one of:
//!   hawk              hawk's protocol. Ranges and transactions are programs
//!   postgres          PostgreSQL's protocol, with prepared statements, and a transaction in one
//!                     batch
//!   postgres-trips    the same with a round trip for each statement of a transaction
//!   mysql             prepared statements, and a round trip for each
//!   redis             a hash for each row
//!
//! Prints events a second, the median and the 99th percentile in microseconds.

use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use hawk::store::Put;
use hawk::value::Value;
use hawk::wire::client::{Client, Reply};
use hawk::wire::{Param, Program, Request};
use mysql::prelude::Queryable;

/// The rows of the table, whose ids are from 1.
const ROWS: u64 = 1_000_000;
/// The ids of a range.
const RANGE: u64 = 100;

#[derive(Clone, Copy, PartialEq)]
enum Work {
    Point,
    Range,
    Sum,
    UpdateIndex,
    UpdateNonIndex,
    Insert,
    /// `oltp_read_write`: 10 points, 4 ranges, 2 updates, and a row deleted and inserted.
    ReadWrite,
}

impl Work {
    fn named(name: &str) -> Result<Work> {
        Ok(match name {
            "point" => Work::Point,
            "range" => Work::Range,
            "sum" => Work::Sum,
            "update_index" => Work::UpdateIndex,
            "update_non_index" => Work::UpdateNonIndex,
            "insert" => Work::Insert,
            "read_write" => Work::ReadWrite,
            _ => bail!("no workload {name}"),
        })
    }
}

/// A statement, as a number in `SQL`, and its parameters.
type Call = (usize, Vec<String>);

const SQL: [&str; 11] = [
    "select c from sbtest1 where id = $1",
    "select c from sbtest1 where id between $1 and $2",
    "select sum(k) from sbtest1 where id between $1 and $2",
    "select c from sbtest1 where id between $1 and $2 order by c",
    "select distinct c from sbtest1 where id between $1 and $2 order by c",
    "update sbtest1 set k = k + 1 where id = $1",
    "update sbtest1 set c = $1 where id = $2",
    "delete from sbtest1 where id = $1",
    "insert into sbtest1 (id, k, c, pad) values ($1, $2, $3, $4)",
    "begin",
    "commit",
];
/// The types of the parameters: PostgreSQL's `int8` and `text`.
const TYPES: [&[u32]; 11] = [
    &[20],
    &[20, 20],
    &[20, 20],
    &[20, 20],
    &[20, 20],
    &[20],
    &[25, 20],
    &[20],
    &[20, 20, 25, 25],
    &[],
    &[],
];

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn id(&mut self) -> u64 {
        self.next() % ROWS + 1
    }

    fn digits(&mut self, groups: usize) -> String {
        let parts = (0..groups).map(|_| format!("{:011}", self.next() % 100_000_000_000));
        parts.collect::<Vec<_>>().join("-")
    }
}

/// The statements of one event, with `new` for the id of a row to insert.
fn calls(work: Work, random: &mut Random, new: u64) -> Vec<Call> {
    let range = |random: &mut Random| {
        let low = random.id();
        vec![low.to_string(), (low + RANGE - 1).to_string()]
    };
    let row = |random: &mut Random, id: u64| {
        vec![
            id.to_string(),
            random.id().to_string(),
            random.digits(10),
            random.digits(5),
        ]
    };
    match work {
        Work::Point => vec![(0, vec![random.id().to_string()])],
        Work::Range => vec![(1, range(random))],
        Work::Sum => vec![(2, range(random))],
        Work::UpdateIndex => vec![(5, vec![random.id().to_string()])],
        Work::UpdateNonIndex => vec![(6, vec![random.digits(10), random.id().to_string()])],
        Work::Insert => vec![(8, row(random, new))],
        Work::ReadWrite => {
            let mut calls: Vec<Call> = vec![(9, vec![])];
            calls.extend((0..10).map(|_| (0, vec![random.id().to_string()])));
            calls.extend((1..5).map(|sql| (sql, range(random))));
            // The ids of the writes are in order, so that no two transactions wait for each
            // other in a ring.
            let mut ids = [random.id(), random.id(), random.id()];
            ids.sort();
            calls.push((5, vec![ids[0].to_string()]));
            calls.push((6, vec![random.digits(10), ids[1].to_string()]));
            calls.push((7, vec![ids[2].to_string()]));
            calls.push((8, row(random, ids[2])));
            calls.push((10, vec![]));
            calls
        }
    }
}

trait System {
    fn event(&mut self, work: Work, random: &mut Random, new: u64) -> Result<()>;
}

struct Hawk(Client);

const HAWK_RANGE: &str = "local lo, hi = ... return sbtest1:rows():where(|id >= lo and id <= hi|):select { 'c' }";
const HAWK_SUM: &str =
    "local lo, hi = ... return sbtest1:rows():where(|id >= lo and id <= hi|):select { s = sum('k') }";
const HAWK_INDEX: &str =
    "local id = ... local r = sbtest1:get(id) if r then sbtest1:update { id = id, k = r.k + 1 } end";
/// sysbench's transaction. hawk runs only the stream a program returns, so the four ranges
/// are returned as one, which runs after the writes.
const HAWK_READ_WRITE: &str = r#"
local points, lows, a, b, c, d, pad, k, RANGE = ...
local t = sbtest1
for _, id in ipairs(points) do local r = t:get(id); local _ = r and r.c end
local function ranged(i) local lo = lows[i]; local hi = lo + RANGE; return t:rows():where(|id >= lo and id < hi|) end
local r = t:get(a)
if r then t:update { id = a, k = r.k + 1 } end
if t:get(b) then t:update { id = b, c = d } end
t:delete(c)
t:insert { id = c, k = k, c = d, pad = pad }
return ranged(1):select { "c" }
  :concat(ranged(2):select { c = sum("k") })
  :concat(ranged(3):select { "c" }:sort { "c" })
  :concat(ranged(4):select { "c" }:distinct():sort { "c" })
"#;

fn int(value: u64) -> Value<'static> {
    Value::Int(value as i64)
}

fn object(fields: &[(&str, Value<'static>)]) -> Value<'static> {
    let fields = fields.iter().map(|(name, value)| (name.to_string(), value.clone()));
    Value::Object(fields.collect::<Vec<_>>().into())
}

impl Hawk {
    /// Runs `text`. Only the programs that write are sent as writing, so that the server's
    /// reader threads answer the rest.
    fn run(&mut self, text: &str, params: Vec<Value<'static>>) -> Result<Reply> {
        self.0.send(&Request::Run {
            program: Program::Text(text.into()),
            params: params.into_iter().map(Param::Value).collect(),
            prepare: None,
            writes: text == HAWK_INDEX || text == HAWK_READ_WRITE,
        })
    }
}

impl System for Hawk {
    /// An event undone by a deadlock, which a table divided into partitions can give, is tried
    /// again with other ids, within the event's time.
    fn event(&mut self, work: Work, random: &mut Random, new: u64) -> Result<()> {
        for _ in 0..10_000 {
            match self.once(work, random, new) {
                Err(error) if error.to_string().contains("deadlock:") => continue,
                outcome => return outcome,
            }
        }
        bail!("nearly every transaction was undone by a deadlock")
    }
}

impl Hawk {
    fn once(&mut self, work: Work, random: &mut Random, new: u64) -> Result<()> {
        let table = || "sbtest1".to_string();
        let mut range = || {
            let low = random.id();
            vec![int(low), int(low + RANGE - 1)]
        };
        match work {
            Work::Point => self.0.send(&Request::Get {
                table: table(),
                key: int(random.id()),
            })?,
            Work::Range => self.run(HAWK_RANGE, range())?,
            Work::Sum => self.run(HAWK_SUM, range())?,
            Work::UpdateIndex => self.run(HAWK_INDEX, vec![int(random.id())])?,
            Work::UpdateNonIndex => self.0.send(&Request::Put {
                table: table(),
                put: Put::Update,
                one: true,
                rows: vec![object(&[
                    ("id", int(random.id())),
                    ("c", Value::Str(random.digits(10).into())),
                ])],
            })?,
            Work::Insert => self.0.send(&Request::Put {
                table: table(),
                put: Put::Insert,
                one: false,
                rows: vec![object(&[
                    ("id", int(new)),
                    ("k", int(random.id())),
                    ("c", Value::Str(random.digits(10).into())),
                    ("pad", Value::Str(random.digits(5).into())),
                ])],
            })?,
            Work::ReadWrite => {
                let mut ids =
                    |count: usize| Value::Array((0..count).map(|_| int(random.id())).collect::<Vec<_>>().into());
                let params = vec![
                    ids(10),
                    ids(4),
                    int(random.id()),
                    int(random.id()),
                    int(random.id()),
                    Value::Str(random.digits(10).into()),
                    Value::Str(random.digits(5).into()),
                    int(random.id()),
                    int(RANGE),
                ];
                // The four ranges give about 300 rows. Fewer would mean that they did not run.
                match self.run(HAWK_READ_WRITE, params)? {
                    Reply::Rows(_, rows) if rows.len() >= 200 => Reply::Values(Vec::new()),
                    Reply::Rows(_, rows) => bail!("read_write gave {} rows", rows.len()),
                    Reply::Values(_) => bail!("read_write gave no rows"),
                }
            }
        };
        Ok(())
    }
}

struct Postgres {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    /// The transactions rolled back, as another client inserted the same id.
    conflicts: usize,
    /// Whether the statements of a transaction go in one batch.
    batched: bool,
}

impl Postgres {
    /// Connects to `user:password@host:port/database`.
    fn connect(url: &str, batched: bool) -> Result<Postgres> {
        let (login, rest) = url.split_once('@').context("user:password@host:port/database")?;
        let (user, password) = login.split_once(':').context("user:password")?;
        let (address, database) = rest.split_once('/').context("host:port/database")?;
        let stream = TcpStream::connect(address)?;
        stream.set_nodelay(true)?;
        let reader = BufReader::with_capacity(1 << 16, stream.try_clone()?);
        let mut client = Postgres {
            stream,
            reader,
            conflicts: 0,
            batched,
        };
        let body = format!("\0\x03\0\0user\0{user}\0database\0{database}\0\0");
        let mut out = (body.len() as u32 + 4).to_be_bytes().to_vec();
        out.extend(body.as_bytes());
        client.stream.write_all(&out)?;
        // The password is asked for, or the connection is trusted.
        let (kind, body) = client.message()?;
        ensure!(kind == b'R', "{}", String::from_utf8_lossy(&body));
        if body[..4] == 3u32.to_be_bytes() {
            let mut out = Vec::new();
            frame(&mut out, b'p', |out| {
                out.extend(password.as_bytes());
                out.push(0);
            });
            client.stream.write_all(&out)?;
        }
        client.ready()?;
        let mut out = Vec::new();
        for (at, (sql, types)) in SQL.iter().zip(TYPES).enumerate() {
            frame(&mut out, b'P', |out| {
                out.extend(format!("s{at}\0{sql}\0").as_bytes());
                out.extend((types.len() as u16).to_be_bytes());
                types.iter().for_each(|oid| out.extend(oid.to_be_bytes()));
            });
        }
        frame(&mut out, b'S', |_| ());
        client.stream.write_all(&out)?;
        client.ready()?;
        Ok(client)
    }

    fn message(&mut self) -> Result<(u8, Vec<u8>)> {
        let mut head = [0; 5];
        self.reader.read_exact(&mut head)?;
        let length = u32::from_be_bytes(head[1..].try_into()?) as usize - 4;
        let mut body = vec![0; length];
        self.reader.read_exact(&mut body)?;
        Ok((head[0], body))
    }

    /// Runs `calls`, and gives whether they were committed.
    fn sent(&mut self, calls: Vec<Call>) -> Result<bool> {
        match self.run(calls) {
            Err(error) if error.to_string().contains("C23505") || error.to_string().contains("deadlock:") => {
                let mut out = Vec::new();
                frame(&mut out, b'Q', |out| out.extend(b"rollback\0"));
                self.stream.write_all(&out)?;
                self.ready()?;
                Ok(false)
            }
            outcome => outcome.map(|()| true),
        }
    }

    /// Reads up to the next `ReadyForQuery`.
    fn ready(&mut self) -> Result<()> {
        let mut failure = None;
        loop {
            let (kind, body) = self.message()?;
            match kind {
                b'Z' => break,
                b'E' => failure = Some(String::from_utf8_lossy(&body).replace('\0', " ")),
                _ => {}
            }
        }
        match failure {
            Some(failure) => bail!("{failure}"),
            None => Ok(()),
        }
    }
}

fn frame(out: &mut Vec<u8>, kind: u8, fill: impl FnOnce(&mut Vec<u8>)) {
    out.push(kind);
    let start = out.len();
    out.extend([0; 4]);
    fill(out);
    let length = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&length.to_be_bytes());
}

impl System for Postgres {
    /// A transaction that conflicts is tried again with other ids, within the event's time.
    fn event(&mut self, work: Work, random: &mut Random, new: u64) -> Result<()> {
        while !self.sent(calls(work, random, new))? {
            self.conflicts += 1;
            ensure!(self.conflicts < 10_000, "nearly every transaction conflicts");
        }
        Ok(())
    }
}

impl Postgres {
    fn run(&mut self, calls: Vec<Call>) -> Result<()> {
        let count = calls.len();
        let mut out = Vec::new();
        for (at, (sql, params)) in calls.into_iter().enumerate() {
            frame(&mut out, b'B', |out| {
                out.extend(format!("\0s{sql}\0\0\0").as_bytes());
                out.extend((params.len() as u16).to_be_bytes());
                for param in &params {
                    out.extend((param.len() as u32).to_be_bytes());
                    out.extend(param.as_bytes());
                }
                out.extend([0, 0]);
            });
            frame(&mut out, b'E', |out| out.extend([0; 5]));
            if !self.batched || at + 1 == count {
                frame(&mut out, b'S', |_| ());
                self.stream.write_all(&out)?;
                out.clear();
                self.ready()?;
            }
        }
        Ok(())
    }
}

struct Mysql {
    connection: mysql::Conn,
    statements: Vec<mysql::Statement>,
}

impl Mysql {
    fn connect(url: &str) -> Result<Mysql> {
        let mut connection = mysql::Conn::new(mysql::Opts::from_url(url)?)?;
        let mut statements = Vec::new();
        for sql in &SQL[..9] {
            let sql = ["$1", "$2", "$3", "$4"]
                .iter()
                .fold(sql.to_string(), |sql, param| sql.replace(param, "?"));
            statements.push(connection.prep(sql)?);
        }
        Ok(Mysql { connection, statements })
    }
}

impl System for Mysql {
    fn event(&mut self, work: Work, random: &mut Random, new: u64) -> Result<()> {
        for (sql, params) in calls(work, random, new) {
            match sql {
                9 | 10 => self.connection.query_drop(SQL[sql])?,
                _ => {
                    let params = params.into_iter().zip(TYPES[sql]).map(|(text, oid)| match oid {
                        20 => mysql::Value::from(text.parse::<i64>().expect("it is a number")),
                        _ => mysql::Value::from(text),
                    });
                    let params = mysql::Params::Positional(params.collect());
                    self.connection.exec_drop(&self.statements[sql], params)?
                }
            }
        }
        Ok(())
    }
}

struct Redis {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
}

impl Redis {
    fn connect(address: &str) -> Result<Redis> {
        let stream = TcpStream::connect(address)?;
        stream.set_nodelay(true)?;
        let reader = BufReader::new(stream.try_clone()?);
        Ok(Redis { stream, reader })
    }

    fn line(&mut self) -> Result<String> {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut self.reader, &mut line)?;
        ensure!(line.ends_with("\r\n") && !line.starts_with('-'), "redis: {line}");
        Ok(line.trim_end().to_string())
    }

    fn command(&mut self, parts: &[&str]) -> Result<()> {
        let mut out = format!("*{}\r\n", parts.len());
        for part in parts {
            out += &format!("${}\r\n{part}\r\n", part.len());
        }
        self.stream.write_all(out.as_bytes())?;
        let line = self.line()?;
        if let Some(length) = line.strip_prefix('$').and_then(|length| length.parse::<usize>().ok()) {
            let mut body = vec![0; length + 2];
            self.reader.read_exact(&mut body)?;
        }
        Ok(())
    }
}

impl System for Redis {
    fn event(&mut self, work: Work, random: &mut Random, new: u64) -> Result<()> {
        let key = format!("sb:{}", random.id());
        match work {
            Work::Point => self.command(&["HGET", &key, "c"]),
            Work::UpdateNonIndex => self.command(&["HSET", &key, "c", &random.digits(10)]),
            Work::Insert => self.command(&[
                "HSET",
                &format!("sb:{new}"),
                "k",
                &random.id().to_string(),
                "c",
                &random.digits(10),
                "pad",
                &random.digits(5),
            ]),
            _ => bail!("redis has no such statement"),
        }
    }
}

fn connect(system: &str, url: &str) -> Result<Box<dyn System>> {
    Ok(match system {
        "hawk" => Box::new(Hawk(Client::connect(url, "", Duration::from_secs(60), false)?)),
        "postgres" => Box::new(Postgres::connect(url, true)?),
        "postgres-trips" => Box::new(Postgres::connect(url, false)?),
        "mysql" => Box::new(Mysql::connect(url)?),
        "redis" => Box::new(Redis::connect(url)?),
        _ => bail!("no system {system}"),
    })
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [system, url, work, clients, seconds] = args.as_slice() else {
        bail!("served SYSTEM URL WORKLOAD CLIENTS SECONDS");
    };
    let work = Work::named(work)?;
    let clients: usize = clients.parse()?;
    let length = Duration::from_secs_f64(seconds.parse()?);
    let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    // Ids that no earlier run has inserted.
    let new = Arc::new(AtomicU64::new(clock.as_micros() as u64));
    let begin = Arc::new(Barrier::new(clients));
    let threads: Vec<_> = (0..clients as u64)
        .map(|at| {
            let (system, url) = (system.clone(), url.clone());
            let (new, begin) = (new.clone(), begin.clone());
            std::thread::spawn(move || -> Result<(Vec<u32>, Duration)> {
                let connected = connect(&system, &url);
                begin.wait();
                let mut server = connected?;
                let mut random = Random((clock.as_nanos() as u64 ^ (at + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1);
                let warm = Instant::now();
                while warm.elapsed() < length / 5 {
                    server.event(work, &mut random, new.fetch_add(1, Ordering::Relaxed))?;
                }
                let mut took = Vec::new();
                let start = Instant::now();
                while start.elapsed() < length {
                    let event = Instant::now();
                    server.event(work, &mut random, new.fetch_add(1, Ordering::Relaxed))?;
                    took.push(event.elapsed().as_micros() as u32);
                }
                Ok((took, start.elapsed()))
            })
        })
        .collect();
    let mut all = Vec::new();
    let mut rate = 0.0;
    for thread in threads {
        let (took, length) = thread.join().expect("a client does not panic")?;
        rate += took.len() as f64 / length.as_secs_f64();
        all.extend(took);
    }
    all.sort_unstable();
    let at = |part: f64| all[((all.len() - 1) as f64 * part) as usize];
    println!("{rate:.0} {} {}", at(0.5), at(0.99));
    Ok(())
}

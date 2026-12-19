//! Connections to other databases, for `connect("postgres://...")` and
//! `connect("mysql://...")`: queries, transactions, and the parts of a transaction that
//! several databases commit; see `script::transactions`.
//!
//! NOTE: neither connection is encrypted.

mod mysql;
mod postgres;

use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Result};

use crate::blocks::Blocks;
use crate::value::Value;

/// What a statement gave.
#[derive(Default)]
pub struct Answer {
    /// The columns of its rows, or none if it gives no rows.
    pub columns: Option<Vec<String>>,
    pub rows: Blocks,
    /// How many rows it changed.
    pub changed: u64,
}

/// A statement that the database refused, with the code it gives, e.g. `42P01`.
#[derive(Debug)]
pub struct Refused {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for Refused {}

/// An open connection. One that fails with anything but `Refused` is broken.
trait Connection {
    fn run(&mut self, sql: &str, params: &[Value<'_>]) -> Result<Answer>;
    /// Whether a statement has failed so that the transaction running can only be rolled
    /// back.
    fn spoiled(&self) -> bool;
    /// The statements that prepare the transaction running as `id`, in order.
    fn preparing(&self, id: &str) -> Result<Vec<String>>;
    /// The statement that begins a transaction to be prepared as `id`.
    fn begin(&self, id: &str) -> Result<String>;
    /// The statements that drop the transaction that `begin()` began.
    fn abandon(&self, id: &str) -> Result<Vec<String>>;
    /// The statement that ends the transaction prepared as `id`.
    fn settle(&self, id: &str, commit: bool) -> Result<String>;
    /// Whether `code` says that no transaction is prepared as the id of `settle()`.
    fn unknown(&self, code: &str) -> bool;
    fn prepared(&mut self) -> Result<Vec<String>>;
}

/// A database, over one connection that is opened again once it has broken.
pub struct Database {
    url: String,
    timeout: Duration,
    connection: Option<Box<dyn Connection>>,
    /// Whether a transaction is running, whose statements need the connection it began on.
    within: bool,
}

/// Whether `url` is one that `Database::connect()` takes.
pub fn takes(url: &str) -> bool {
    ["postgres://", "postgresql://", "mysql://"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
}

impl Database {
    pub fn connect(url: &str, timeout: Duration) -> Result<Database> {
        let mut database = Database {
            url: url.to_string(),
            timeout,
            connection: None,
            within: false,
        };
        database.open()?;
        Ok(database)
    }

    /// The address without its password.
    pub fn name(&self) -> String {
        let (scheme, rest) = self.url.split_once("://").unwrap_or(("", &self.url));
        let place = rest.rsplit_once('@').map_or(rest, |(_, place)| place);
        format!("{scheme}://{}", place.split('?').next().unwrap_or_default())
    }

    fn open(&mut self) -> Result<&mut Box<dyn Connection>> {
        if self.connection.is_none() {
            ensure!(
                !self.within,
                "the connection broke, so the transaction that was running is rolled back"
            );
            let opened: Result<Box<dyn Connection>> = match self.url.starts_with("mysql://") {
                true => mysql::open(&self.url, self.timeout),
                false => postgres::open(&self.url, self.timeout),
            };
            let name = self.name();
            let opened = opened.map_err(|error| anyhow!("cannot connect to {name}: {error:#}"))?;
            self.connection = Some(opened);
        }
        Ok(self.connection.as_mut().expect("the connection is open"))
    }

    /// Runs the statement `sql`. A parameter is `$1` in PostgreSQL, and `?` in MySQL.
    pub fn run(&mut self, sql: &str, params: &[Value<'_>]) -> Result<Answer> {
        let answer = self.open()?.run(sql, params);
        if answer.as_ref().is_err_and(|error| !error.is::<Refused>()) {
            self.connection = None;
        }
        answer
    }

    /// Begins a transaction, which `commit()` or `rollback()` ends.
    pub fn begin(&mut self) -> Result<()> {
        ensure!(!self.within, "a transaction is running already");
        self.run("BEGIN", &[])?;
        self.within = true;
        Ok(())
    }

    /// Fails if the transaction running cannot commit.
    fn whole(&mut self) -> Result<()> {
        ensure!(
            !self.open()?.spoiled(),
            "a statement of the transaction failed, so it is rolled back"
        );
        Ok(())
    }

    pub fn commit(&mut self) -> Result<()> {
        self.whole()?;
        self.run("COMMIT", &[])?;
        self.within = false;
        Ok(())
    }

    pub fn rollback(&mut self) {
        if self.connection.is_some() && self.run("ROLLBACK", &[]).is_err() {
            self.connection = None;
        }
        self.within = false;
    }

    /// Begins a transaction, which `prepare()` or `abandon()` ends.
    pub fn begin_prepared(&mut self, id: &str) -> Result<()> {
        ensure!(!id.is_empty(), "a prepared transaction needs an id");
        ensure!(
            !self.within,
            "a transaction is prepared by itself, and not within another"
        );
        let begin = self.open()?.begin(id)?;
        self.run(&begin, &[])?;
        self.within = true;
        Ok(())
    }

    /// Prepares the transaction that `begin_prepared()` began. It then lasts until
    /// `settle()`, also when the database restarts.
    pub fn prepare(&mut self, id: &str) -> Result<()> {
        self.whole()?;
        for sql in self.open()?.preparing(id)? {
            self.run(&sql, &[])?;
        }
        self.within = false;
        Ok(())
    }

    pub fn abandon(&mut self, id: &str) {
        let statements = match &self.connection {
            Some(connection) => connection.abandon(id).unwrap_or_default(),
            None => Vec::new(),
        };
        for sql in statements {
            // One of them fails if the transaction has ended already.
            let _ = self.run(&sql, &[]);
        }
        self.within = false;
    }

    /// Commits the transaction prepared as `id` or rolls it back, and gives whether there
    /// was one.
    pub fn settle(&mut self, id: &str, commit: bool) -> Result<bool> {
        ensure!(!self.within, "a transaction is running");
        let sql = self.open()?.settle(id, commit)?;
        match self.run(&sql, &[]) {
            Ok(_) => Ok(true),
            Err(error) => match error.downcast_ref::<Refused>() {
                Some(refused) if self.open()?.unknown(&refused.code) => Ok(false),
                _ => Err(error),
            },
        }
    }

    /// The ids of the transactions that are prepared in the database.
    pub fn prepared(&mut self) -> Result<Vec<String>> {
        self.open()?.prepared()
    }
}

/// The parts of an address.
struct Address {
    user: String,
    password: String,
    host: String,
    port: u16,
    database: String,
}

/// Reads `postgres://user:password@host:5432/database`, where the port is `port` if it is left
/// out.
fn address(url: &str, port: u16) -> Result<Address> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let (rest, options) = rest.split_once('?').unwrap_or((rest, ""));
    if let Some((option, _)) = options.split('&').filter_map(|option| option.split_once('=')).next() {
        bail!("no option of an address is called \"{option}\"");
    }
    let (login, place) = rest.rsplit_once('@').unwrap_or(("", rest));
    let (user, password) = login.split_once(':').unwrap_or((login, ""));
    let (host, database) = place.split_once('/').unwrap_or((place, ""));
    let (host, port) = match host.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().map_err(|_| anyhow!("{port} is no port"))?),
        None => (host, port),
    };
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    ensure!(
        !user.is_empty(),
        "the address names no user, as postgres://ann@host/shop does"
    );
    Ok(Address {
        user: decoded(user)?,
        password: decoded(password)?,
        host: host.to_string(),
        port,
        database: decoded(database)?,
    })
}

/// `text` with each `%40` as the byte it stands for.
fn decoded(text: &str) -> Result<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let digits = [bytes.next().unwrap_or(0), bytes.next().unwrap_or(0)];
        let digits = std::str::from_utf8(&digits).ok();
        let byte = digits.and_then(|digits| u8::from_str_radix(digits, 16).ok());
        out.push(byte.ok_or_else(|| anyhow!("a % in an address is followed by two hexadecimal digits"))?);
    }
    Ok(String::from_utf8(out)?)
}

/// `text` as a value of `kind`, or as text if it is none, e.g. the date `infinity`.
fn scalar(kind: crate::scalar::Kind, text: &str) -> Value<'static> {
    let text = Value::Str(text.to_string().into());
    crate::scalar::convert(kind, &text).unwrap_or(text)
}

/// The value of the JSON in `text`.
fn json(text: &str) -> Value<'static> {
    serde_json::from_str(text).unwrap_or_else(|_| Value::Str(text.to_string().into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_read_in_its_parts() {
        let read = address("postgres://ann:p%40ss@db:5433/shop", 5432).unwrap();
        assert_eq!(
            (&*read.user, &*read.password, &*read.host, read.port, &*read.database),
            ("ann", "p@ss", "db", 5433, "shop")
        );
        let read = address("mysql://root@/shop", 3306).unwrap();
        assert_eq!((&*read.host, read.port), ("127.0.0.1", 3306));
        assert!(address("postgres://db/shop", 5432).is_err());
        assert!(address("postgres://ann@db/shop?sslmode=require", 5432).is_err());
        assert!(address("postgres://a%zz@db/shop", 5432).is_err());
    }
}

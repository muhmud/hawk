//! What a connection keeps between its batches. It goes with each batch, so that any thread
//! can answer it; see `crate::readers`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Result;

use super::server::{Message, Reply, Shape};
use crate::blocks::Blocks;
use crate::value::Value;

/// The text of a statement and the types of its parameters, by which each thread finds the
/// statement as it has bound it.
#[derive(PartialEq, Eq, Hash)]
pub struct Text {
    pub sql: String,
    pub types: Vec<u32>,
}

impl Text {
    pub fn new(sql: &str, types: &[u32]) -> Arc<Text> {
        Arc::new(Text {
            sql: sql.to_string(),
            types: types.to_vec(),
        })
    }
}

#[derive(Default)]
pub struct Connection {
    pub statements: HashMap<String, Arc<Text>>,
    pub portals: HashMap<String, Portal>,
    pub block: Block,
    /// Set by a failure, until the batch that ends with a sync.
    pub skipping: bool,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Block {
    #[default]
    None,
    Open,
    Failed,
}

pub struct Portal {
    pub text: Arc<Text>,
    pub params: Vec<Value<'static>>,
    pub shape: Shape,
    /// Its rows once it has run, and how many were sent.
    pub ran: Option<(Rows, usize)>,
}

/// The rows of an answer.
pub enum Rows {
    Few(Vec<Vec<Value<'static>>>),
    Many(Arc<Blocks>),
}

impl Rows {
    pub fn len(&self) -> usize {
        match self {
            Rows::Few(rows) => rows.len(),
            Rows::Many(rows) => rows.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn write(&self, reply: &mut Reply, start: usize, count: usize, shape: &Shape) -> Result<()> {
        match self {
            Rows::Few(rows) => rows[start..start + count]
                .iter()
                .try_for_each(|row| reply.row(row, shape)),
            Rows::Many(rows) => {
                reply.rows(rows, start, count, shape);
                Ok(())
            }
        }
    }
}

pub fn lock(connection: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
    connection.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Connection {
    /// The status that `Reply::ready()` takes.
    pub fn status(&self) -> u8 {
        match self.block {
            Block::None => b'I',
            Block::Open => b'T',
            Block::Failed => b'E',
        }
    }

    /// Whether `messages` may only read, by how their statements begin. It may be wrong
    /// either way, e.g. of `with` and an insert, or of several statements.
    pub fn may_read(&self, messages: &[Message]) -> bool {
        let reads = |sql: &str| {
            let word = sql
                .trim_start()
                .split(|letter: char| !letter.is_ascii_alphabetic())
                .next();
            let writes = ["insert", "update", "delete", "merge", "truncate"];
            !word.is_some_and(|word| writes.iter().any(|known| word.eq_ignore_ascii_case(known)))
        };
        messages.iter().all(|message| match message {
            Message::Query(sql) | Message::Parse { sql, .. } => reads(sql),
            Message::Bind { statement, .. } => self.statements.get(statement).is_none_or(|text| reads(&text.sql)),
            Message::Execute(portal, _) => self.portals.get(portal).is_none_or(|portal| reads(&portal.text.sql)),
            _ => true,
        })
    }
}

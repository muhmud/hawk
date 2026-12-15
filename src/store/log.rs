//! The write-ahead log of a store: one record for each commit, appended before the
//! commit is acknowledged, and replayed over the last checkpoint when the store opens.
//!
//! Glossary:
//!   record  a commit's changes, framed as `[length u32][crc32 u32][payload]`, where
//!           the payload is the LSN and the changes
//!   LSN     the number of a record, which rises by one each commit
//!   torn    a record that a crash cut short, so its length or its CRC is wrong. It
//!           and anything after it are cut off when the log is opened

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result};

use super::codec::{self, Reader};
use crate::value::Value;

/// A change to one row.
#[derive(Clone, Debug)]
pub enum Op {
    /// The row, as an object, whose key is that of the row it adds or replaces.
    Put {
        table: String,
        row: Value<'static>,
    },
    Delete {
        table: String,
        key: Vec<u8>,
    },
}

impl Op {
    pub fn table(&self) -> &str {
        match self {
            Op::Put { table, .. } | Op::Delete { table, .. } => table,
        }
    }
}

#[derive(Debug)]
pub struct Record {
    pub lsn: u64,
    pub ops: Vec<Op>,
}

pub struct Log {
    file: File,
    /// The bytes of whole records in the file.
    end: u64,
}

impl Log {
    /// Opens the log at `path`, making it if there is none, and gives its records.
    /// A torn record is cut off, with a warning.
    pub fn open(path: &Path) -> Result<(Log, Vec<Record>)> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut records = Vec::new();
        let mut at = 0usize;
        while let Some(record) = framed(&bytes[at..]) {
            let (payload, size) = record;
            match decoded(payload) {
                Ok(record) => records.push(record),
                Err(_) => break,
            }
            at += size;
        }
        if at < bytes.len() {
            eprintln!(
                "hawk: {}: cut off {} bytes of a record that a crash left unfinished",
                path.display(),
                bytes.len() - at
            );
            file.set_len(at as u64)?;
            file.sync_all()?;
        }
        file.seek(SeekFrom::Start(at as u64))?;
        Ok((Log { file, end: at as u64 }, records))
    }

    /// Appends `record`, and with `sync`, waits until it is on disk.
    pub fn append(&mut self, record: &Record, sync: bool) -> Result<()> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&record.lsn.to_le_bytes());
        codec::varint(&mut payload, record.ops.len() as u64);
        for op in &record.ops {
            match op {
                Op::Put { table, row } => {
                    payload.push(1);
                    codec::text(&mut payload, table);
                    codec::put(&mut payload, row);
                }
                Op::Delete { table, key } => {
                    payload.push(2);
                    codec::text(&mut payload, table);
                    codec::varint(&mut payload, key.len() as u64);
                    payload.extend_from_slice(key);
                }
            }
        }
        let framed = frame(&payload);
        self.file.write_all(&framed)?;
        self.end += framed.len() as u64;
        if sync {
            self.file.sync_data()?;
        }
        Ok(())
    }

    /// Empties the log, once a checkpoint holds every change in it.
    pub fn reset(&mut self) -> Result<()> {
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.sync_all()?;
        self.end = 0;
        Ok(())
    }

    /// The bytes the log holds.
    pub fn len(&self) -> u64 {
        self.end
    }
}

/// `payload` with its length and CRC before it.
pub fn frame(payload: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(payload.len() + 8);
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    framed.extend_from_slice(payload);
    framed
}

/// The payload of the frame at the start of `bytes` and the frame's size, or `None` if
/// it is torn.
pub fn framed(bytes: &[u8]) -> Option<(&[u8], usize)> {
    let length = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
    let crc = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let payload = bytes.get(8..8 + length)?;
    (crc32fast::hash(payload) == crc).then_some((payload, 8 + length))
}

fn decoded(payload: &[u8]) -> Result<Record> {
    let mut reader = Reader::new(payload);
    let lsn = reader.u64()?;
    let count = reader.varint()?;
    let mut ops = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let tag = reader.byte()?;
        let table = reader.text()?.to_string();
        ops.push(match tag {
            1 => Op::Put {
                table,
                row: reader.value()?,
            },
            2 => Op::Delete {
                table,
                key: reader.bytes()?.to_vec(),
            },
            tag => anyhow::bail!("no change has the tag {tag}"),
        });
    }
    Ok(Record { lsn, ops })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_torn_record_is_cut_off() {
        let dir = std::env::temp_dir().join(format!("hawk-log-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("log");
        let _ = std::fs::remove_file(&path);
        let (mut log, records) = Log::open(&path).unwrap();
        assert!(records.is_empty());
        for lsn in 1..=2 {
            let ops = vec![Op::Delete {
                table: "t".to_string(),
                key: vec![lsn as u8],
            }];
            log.append(&Record { lsn, ops }, true).unwrap();
        }
        let whole = log.len();
        drop(log);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[9, 0, 0, 0, 1, 2]).unwrap();
        drop(file);
        let (log, records) = Log::open(&path).unwrap();
        assert_eq!(records.iter().map(|record| record.lsn).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(log.len(), whole);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), whole);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

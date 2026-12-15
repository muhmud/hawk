//! The write-ahead log of a store: one record for each commit, appended before the
//! commit is acknowledged, and replayed over the last checkpoint when the store opens.
//!
//! Glossary:
//!   record  a commit's changes, framed as `[length u32][crc32 u32][payload]`, where
//!           the payload is the LSN and the changes
//!   LSN     the number of a record, which rises by one each commit
//!   torn    a record that a crash cut short, so its length or its CRC is wrong. It
//!           and anything after it are cut off when the log is opened
//!   reserved the bytes of the file past the records, zeros that `reserve()` allocates
//!           ahead, so that the sync of an append need not also record a new size
//!   pending a log whose last records are written but not yet synced, while syncs are
//!           deferred; see `defer()`
//!
//! Group commit: while hawk serves, a commit's sync is deferred, and `sync_pending()`
//! syncs every pending log at once. `http::Reply` calls it before it sends the first
//! byte of a response, so no client hears of a commit before it is on disk.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};

use super::codec::{self, Reader};
use crate::value::Value;

/// A change to one row.
#[derive(Clone)]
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
    /// A row as its table's schema orders its fields, which is logged as the `Put` of
    /// the row as an object, so that a write need not make the object.
    Row {
        table: std::rc::Rc<super::Table>,
        row: super::Row,
    },
}

impl Op {
    pub fn table(&self) -> &str {
        match self {
            Op::Put { table, .. } | Op::Delete { table, .. } => table,
            Op::Row { table, .. } => &table.name,
        }
    }
}

pub struct Record {
    pub lsn: u64,
    pub ops: Vec<Op>,
}

pub struct Log {
    file: File,
    /// The bytes of whole records in the file.
    end: u64,
    /// The size of the file, records and reserved bytes.
    size: u64,
    /// The file again, which `PENDING` holds while it waits for a sync, and whether it
    /// does.
    shared: Arc<(File, AtomicBool)>,
}

/// The bytes the log file grows by; see `reserve()`.
const RESERVED: u64 = 4 << 20;

/// Whether syncs are deferred; see `defer()`.
static DEFERRING: AtomicBool = AtomicBool::new(false);

/// The logs that wait for a sync.
static PENDING: Mutex<Vec<Arc<(File, AtomicBool)>>> = Mutex::new(Vec::new());

/// Defers the syncs of commits until `sync_pending()`, or syncs each commit again.
pub fn defer(deferring: bool) {
    DEFERRING.store(deferring, Ordering::SeqCst);
}

/// Syncs every log that has records written since its last sync.
pub fn sync_pending() -> std::io::Result<()> {
    let pending = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    for log in pending {
        log.1.store(false, Ordering::SeqCst);
        log.0.sync_data()?;
    }
    Ok(())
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
        let reserved = bytes[at..].iter().all(|byte| *byte == 0);
        if at < bytes.len() && !reserved {
            eprintln!(
                "hawk: {}: cut off {} bytes of a record that a crash left unfinished",
                path.display(),
                bytes.len() - at
            );
            file.set_len(at as u64)?;
            file.sync_all()?;
        }
        file.seek(SeekFrom::Start(at as u64))?;
        let shared = Arc::new((file.try_clone()?, AtomicBool::new(false)));
        Ok((
            Log {
                file,
                end: at as u64,
                size: if reserved { bytes.len() as u64 } else { at as u64 },
                shared,
            },
            records,
        ))
    }

    /// Appends `record`, and with `sync`, waits until it is on disk, or while syncs are
    /// deferred, leaves the log pending.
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
                Op::Row { table, row } => {
                    payload.push(1);
                    codec::text(&mut payload, &table.name);
                    payload.push(7);
                    codec::varint(&mut payload, row.len() as u64);
                    for ((name, _), value) in table.schema.fields.iter().zip(row.iter()) {
                        codec::text(&mut payload, name);
                        codec::put(&mut payload, value);
                    }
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
        self.reserve(self.end + framed.len() as u64)?;
        self.file.write_all(&framed)?;
        self.end += framed.len() as u64;
        match (sync, DEFERRING.load(Ordering::SeqCst)) {
            (false, _) => {}
            (true, false) => self.file.sync_data()?,
            (true, true) => {
                if !self.shared.1.swap(true, Ordering::SeqCst) {
                    PENDING
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(self.shared.clone());
                }
            }
        }
        Ok(())
    }

    /// Empties the log, once a checkpoint holds every change in it.
    pub fn reset(&mut self) -> Result<()> {
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.sync_all()?;
        self.end = 0;
        self.size = 0;
        Ok(())
    }

    /// Grows the file by `RESERVED` at a time until it holds `bytes`; see `reserved` in
    /// the glossary. It reserves nothing off Linux.
    fn reserve(&mut self, bytes: u64) -> Result<()> {
        if bytes <= self.size {
            return Ok(());
        }
        let size = bytes.div_ceil(RESERVED) * RESERVED;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: the descriptor is the log's open file.
            let failed = unsafe { libc::posix_fallocate(self.file.as_raw_fd(), 0, size as libc::off_t) };
            if failed != 0 {
                return Err(std::io::Error::from_raw_os_error(failed)).context("cannot grow the log");
            }
        }
        self.size = size;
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

    #[test]
    fn records_after_reserved_bytes_reopen_where_they_ended() {
        let dir = std::env::temp_dir().join(format!("hawk-log-reserved-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("log");
        let _ = std::fs::remove_file(&path);
        let record = |lsn: u64| Record {
            lsn,
            ops: vec![Op::Delete {
                table: "t".to_string(),
                key: vec![lsn as u8],
            }],
        };
        let (mut log, _) = Log::open(&path).unwrap();
        log.append(&record(1), true).unwrap();
        drop(log);
        let (mut log, records) = Log::open(&path).unwrap();
        assert_eq!(records.len(), 1);
        log.append(&record(2), true).unwrap();
        let whole = log.len();
        drop(log);
        let (log, records) = Log::open(&path).unwrap();
        assert_eq!(records.iter().map(|record| record.lsn).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(log.len(), whole);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

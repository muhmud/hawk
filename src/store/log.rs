//! The write-ahead log of a store: one record for each commit, appended before the
//! commit is acknowledged, and replayed over the last checkpoint when the store opens.
//!
//! Glossary:
//!   record  a commit's changes, framed as `[length u32][crc32 u32][payload]`, where
//!           the payload is the LSN and the changes
//!   LSN     the number of a record, which rises by one each commit
//!   torn    a record that a crash cut short, so its length or its CRC is wrong. It
//!           and anything after it are cut off when the log is opened. A record whose
//!           CRC is right but that does not decode is not torn, and the log does not open
//!   reserved the bytes of the file past the records, zeros that `reserve()` allocates
//!           ahead, so that the sync of an append need not also record a new size. They
//!           start where a length is 0, as no record is empty
//!   pending a log whose last records are written but not yet synced, while syncs are
//!           deferred; see `defer()`
//!   failed  a log whose write could not be undone, or whose sync failed, so what its
//!           file holds is unknown. It takes no more records until the store is opened
//!           again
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
    shared: Arc<Shared>,
}

/// What `PENDING` holds of a log while it waits for a sync.
struct Shared {
    file: File,
    /// Whether the log is in `PENDING`.
    pending: AtomicBool,
    /// Whether the log has failed; see the glossary.
    failed: AtomicBool,
}

/// The bytes the log file grows by; see `reserve()`.
const RESERVED: u64 = 4 << 20;

/// Whether syncs are deferred; see `defer()`.
static DEFERRING: AtomicBool = AtomicBool::new(false);

/// The logs that wait for a sync.
static PENDING: Mutex<Vec<Arc<Shared>>> = Mutex::new(Vec::new());

/// Defers the syncs of commits until `sync_pending()`, or syncs each commit again.
pub fn defer(deferring: bool) {
    DEFERRING.store(deferring, Ordering::SeqCst);
}

/// Syncs every log that has records written since its last sync, and gives the first
/// error. A log whose sync fails has failed; see the glossary.
pub fn sync_pending() -> std::io::Result<()> {
    let pending = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    let mut result = Ok(());
    for log in pending {
        log.pending.store(false, Ordering::SeqCst);
        if let Err(error) = log.file.sync_data() {
            log.failed.store(true, Ordering::SeqCst);
            result = result.and(Err(error));
        }
    }
    result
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
        while bytes.get(at..at + 4).is_some_and(|length| length != [0; 4]) {
            let Some((payload, size)) = framed(&bytes[at..]) else {
                break;
            };
            let record = decoded(payload).with_context(|| {
                format!(
                    "{}: the record at byte {at} is whole but cannot be read, as if a newer hawk wrote it",
                    path.display()
                )
            })?;
            records.push(record);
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
        let shared = Arc::new(Shared {
            file: file.try_clone()?,
            pending: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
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
    /// deferred, leaves the log pending. A write that fails is cut off the file.
    pub fn append(&mut self, record: &Record, sync: bool) -> Result<()> {
        anyhow::ensure!(
            !self.shared.failed.load(Ordering::SeqCst),
            "the store's log failed a write or a sync, so it takes no more commits until the store is opened again"
        );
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
        if let Err(error) = self.file.write_all(&framed) {
            self.cut_off();
            return Err(error).context("cannot write to the store's log");
        }
        self.end += framed.len() as u64;
        match (sync, DEFERRING.load(Ordering::SeqCst)) {
            (false, _) => {}
            (true, false) => {
                if let Err(error) = self.file.sync_data() {
                    self.shared.failed.store(true, Ordering::SeqCst);
                    return Err(error).context("cannot sync the store's log");
                }
            }
            (true, true) => {
                if !self.shared.pending.swap(true, Ordering::SeqCst) {
                    PENDING
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(self.shared.clone());
                }
            }
        }
        Ok(())
    }

    /// Cuts the file back to its whole records, after a write that may have left part
    /// of a record, which would hide the records after it from `open()`. The log has
    /// failed if this fails too.
    fn cut_off(&mut self) {
        let cut = self.file.set_len(self.end).and_then(|()| self.file.seek(SeekFrom::Start(self.end)));
        match cut {
            Ok(_) => self.size = self.end,
            Err(_) => self.shared.failed.store(true, Ordering::SeqCst),
        }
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

    /// A log in a new directory named after `name`, and the path of its file.
    fn new_log(name: &str) -> (Log, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("hawk-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log");
        (Log::open(&path).unwrap().0, path)
    }

    fn record(lsn: u64) -> Record {
        Record {
            lsn,
            ops: vec![Op::Delete {
                table: "t".to_string(),
                key: vec![lsn as u8],
            }],
        }
    }

    fn lsns(path: &Path) -> Vec<u64> {
        Log::open(path).unwrap().1.iter().map(|record| record.lsn).collect()
    }

    #[test]
    fn a_whole_record_that_does_not_decode_stops_the_open() {
        let (mut log, path) = new_log("unknown");
        log.append(&record(1), true).unwrap();
        let mut payload = 2u64.to_le_bytes().to_vec();
        codec::varint(&mut payload, 1);
        payload.push(9);
        codec::text(&mut payload, "t");
        log.file.write_all(&frame(&payload)).unwrap();
        log.end += frame(&payload).len() as u64;
        log.append(&record(3), true).unwrap();
        drop(log);
        let size = std::fs::metadata(&path).unwrap().len();
        let error = Log::open(&path).err().unwrap();
        assert!(format!("{error:#}").contains("cannot be read"), "{error:#}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The part of a record that a failed write left is cut off, so the records
    /// appended after it are replayed.
    #[test]
    fn a_failed_write_is_cut_off() {
        let (mut log, path) = new_log("cut");
        log.append(&record(1), true).unwrap();
        log.file.write_all(&[40, 0, 0, 0, 1, 2, 3]).unwrap();
        log.cut_off();
        log.append(&record(2), true).unwrap();
        drop(log);
        assert_eq!(lsns(&path), [1, 2]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A log that cannot cut off a failed write takes no more records.
    #[test]
    fn a_write_that_cannot_be_cut_off_fails_the_log() {
        let (mut log, path) = new_log("uncut");
        log.append(&record(1), true).unwrap();
        log.file = File::open(&path).unwrap();
        assert!(log.append(&record(2), true).is_err());
        log.file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let error = log.append(&record(3), true).err().unwrap();
        assert!(error.to_string().contains("no more commits"), "{error}");
        drop(log);
        assert_eq!(lsns(&path), [1]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A failed sync fails that log alone, and the other pending logs are still synced
    /// and can be pending again.
    #[test]
    fn a_failed_sync_fails_its_log_alone() {
        let (mut good, path) = new_log("sync");
        good.append(&record(1), false).unwrap();
        let bad = Arc::new(Shared {
            file: OpenOptions::new().write(true).open("/dev/null").unwrap(),
            pending: AtomicBool::new(true),
            failed: AtomicBool::new(false),
        });
        good.shared.pending.store(true, Ordering::SeqCst);
        PENDING.lock().unwrap().extend([bad.clone(), good.shared.clone()]);
        assert!(sync_pending().is_err());
        assert!(bad.failed.load(Ordering::SeqCst));
        assert!(!good.shared.failed.load(Ordering::SeqCst));
        assert!(!good.shared.pending.load(Ordering::SeqCst));
        assert!(!PENDING.lock().unwrap().iter().any(|log| Arc::ptr_eq(log, &good.shared)));
        good.append(&record(2), true).unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A sync that fails as a commit's own fails the log.
    #[test]
    fn a_failed_sync_of_a_commit_fails_the_log() {
        let (mut log, path) = new_log("own-sync");
        log.append(&record(1), true).unwrap();
        log.file = OpenOptions::new().write(true).open("/dev/null").unwrap();
        assert!(log.append(&record(2), true).is_err());
        assert!(log.shared.failed.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

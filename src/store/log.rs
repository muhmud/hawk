//! The write-ahead log of a store: one record for each commit, appended before the
//! commit is acknowledged, and replayed over the last checkpoint when the store opens.
//!
//! Glossary:
//!   record  a commit's changes, framed as `[length u32][crc32 u32][payload]`, where
//!           the payload is the LSN and the changes
//!   id      the number a table is logged by, e.g. `Delete { id: 3, .. }`. A `Table`
//!           op names it, and a row's values are in the order of the fields its last
//!           `Table` op gives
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

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};

use super::codec::{self, Reader};
use super::disk::{Disk, Handle};
use crate::value::Value;

/// A change to a table or to one of its rows.
#[derive(Clone)]
pub enum Op {
    /// From this record on, the table `id` is named `name`, and its rows are logged
    /// with `fields`, in their order.
    Table {
        id: u64,
        name: String,
        fields: Vec<String>,
    },
    /// A row's values, which add or replace the row with its key.
    Put {
        id: u64,
        values: Vec<Value<'static>>,
    },
    Delete {
        id: u64,
        key: Vec<u8>,
    },
    /// A row of a declared table, which is logged as a `Put`, so that a write need not
    /// copy its values.
    Row {
        table: std::rc::Rc<super::Table>,
        row: super::Row,
    },
}

pub struct Record {
    pub lsn: u64,
    pub ops: Vec<Op>,
}

pub struct Log {
    /// The bytes of whole records in the file.
    end: u64,
    /// The size of the file, records and reserved bytes.
    size: u64,
    shared: Arc<Shared>,
}

/// The log's file, and what `PENDING` holds of the log while it waits for a sync.
struct Shared {
    file: Arc<dyn Handle>,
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
        if let Err(error) = log.file.sync(false) {
            log.failed.store(true, Ordering::SeqCst);
            result = result.and(Err(error));
        }
    }
    result
}

impl Log {
    /// Opens the log at `path`, making it if there is none, and gives its records.
    /// A torn record is cut off, with a warning.
    pub fn open(disk: &dyn Disk, path: &Path) -> Result<(Log, Vec<Record>)> {
        let file = disk
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let mut bytes = vec![0; file.size()? as usize];
        file.read_at(&mut bytes, 0)?;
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
            file.sync(true)?;
        }
        let shared = Arc::new(Shared {
            file,
            pending: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
        Ok((
            Log {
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
                Op::Put { id, values } => put(&mut payload, *id, values),
                Op::Row { table, row } => put(&mut payload, table.id, row),
                Op::Delete { id, key } => {
                    payload.push(2);
                    codec::varint(&mut payload, *id);
                    codec::varint(&mut payload, key.len() as u64);
                    payload.extend_from_slice(key);
                }
                Op::Table { id, name, fields } => {
                    payload.push(3);
                    codec::varint(&mut payload, *id);
                    codec::text(&mut payload, name);
                    codec::varint(&mut payload, fields.len() as u64);
                    for field in fields {
                        codec::text(&mut payload, field);
                    }
                }
            }
        }
        let framed = frame(&payload);
        self.reserve(self.end + framed.len() as u64)?;
        if let Err(error) = self.shared.file.write_at(&framed, self.end) {
            self.cut_off();
            return Err(error).context("cannot write to the store's log");
        }
        self.end += framed.len() as u64;
        match (sync, DEFERRING.load(Ordering::SeqCst)) {
            (false, _) => {}
            (true, false) => {
                if let Err(error) = self.shared.file.sync(false) {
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
        match self.shared.file.set_len(self.end) {
            Ok(()) => self.size = self.end,
            Err(_) => self.shared.failed.store(true, Ordering::SeqCst),
        }
    }

    /// Empties the log, once a checkpoint holds every change in it.
    pub fn reset(&mut self) -> Result<()> {
        self.shared.file.set_len(0)?;
        self.shared.file.sync(true)?;
        self.end = 0;
        self.size = 0;
        Ok(())
    }

    /// Grows the file by `RESERVED` at a time until it holds `bytes`; see `reserved` in
    /// the glossary.
    fn reserve(&mut self, bytes: u64) -> Result<()> {
        if bytes <= self.size {
            return Ok(());
        }
        let size = bytes.div_ceil(RESERVED) * RESERVED;
        self.shared.file.allocate(size).context("cannot grow the log")?;
        self.size = size;
        Ok(())
    }

    /// The bytes the log holds.
    pub fn len(&self) -> u64 {
        self.end
    }
}

/// Writes a `Put` of `values` to the table `id`.
fn put(payload: &mut Vec<u8>, id: u64, values: &[Value<'_>]) {
    payload.push(1);
    codec::varint(payload, id);
    codec::varint(payload, values.len() as u64);
    for value in values {
        codec::put(payload, value);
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
    let count = reader.count()?;
    let mut ops = Vec::with_capacity(count);
    for _ in 0..count {
        let tag = reader.byte()?;
        let id = reader.varint()?;
        ops.push(match tag {
            1 => Op::Put {
                id,
                values: (0..reader.count()?).map(|_| reader.value()).collect::<Result<_>>()?,
            },
            2 => Op::Delete {
                id,
                key: reader.bytes()?.to_vec(),
            },
            3 => Op::Table {
                id,
                name: reader.text()?.to_string(),
                fields: (0..reader.count()?)
                    .map(|_| reader.text().map(str::to_string))
                    .collect::<Result<_>>()?,
            },
            tag => anyhow::bail!("no change has the tag {tag}"),
        });
    }
    Ok(Record { lsn, ops })
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;

    use super::super::disk::{Real, Sim};
    use super::*;

    /// A path for a log in a new directory named after `name`.
    fn new_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hawk-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("log")
    }

    /// A log on a simulated disk, at `/log`.
    fn simulated() -> (Arc<Sim>, Log) {
        let sim = Sim::new();
        sim.create_dir_all(Path::new("/")).unwrap();
        let (log, _) = Log::open(&sim, Path::new("/log")).unwrap();
        (sim, log)
    }

    fn record(lsn: u64) -> Record {
        Record {
            lsn,
            ops: vec![Op::Delete {
                id: 1,
                key: vec![lsn as u8],
            }],
        }
    }

    fn lsns(disk: &dyn Disk, path: &Path) -> Vec<u64> {
        Log::open(disk, path)
            .unwrap()
            .1
            .iter()
            .map(|record| record.lsn)
            .collect()
    }

    #[test]
    fn a_torn_record_is_cut_off() {
        let path = new_path("torn");
        let (mut log, records) = Log::open(&Real, &path).unwrap();
        assert!(records.is_empty());
        for lsn in 1..=2 {
            log.append(&record(lsn), true).unwrap();
        }
        let whole = log.len();
        drop(log);
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[9, 0, 0, 0, 1, 2]).unwrap();
        drop(file);
        let (log, records) = Log::open(&Real, &path).unwrap();
        assert_eq!(records.iter().map(|record| record.lsn).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(log.len(), whole);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), whole);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn records_after_reserved_bytes_reopen_where_they_ended() {
        let path = new_path("reserved");
        let (mut log, _) = Log::open(&Real, &path).unwrap();
        log.append(&record(1), true).unwrap();
        drop(log);
        let (mut log, records) = Log::open(&Real, &path).unwrap();
        assert_eq!(records.len(), 1);
        log.append(&record(2), true).unwrap();
        let whole = log.len();
        drop(log);
        let (log, records) = Log::open(&Real, &path).unwrap();
        assert_eq!(records.iter().map(|record| record.lsn).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(log.len(), whole);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_whole_record_that_does_not_decode_stops_the_open() {
        let (sim, mut log) = simulated();
        log.append(&record(1), true).unwrap();
        let mut payload = 2u64.to_le_bytes().to_vec();
        codec::varint(&mut payload, 1);
        payload.push(9);
        codec::varint(&mut payload, 1);
        log.shared.file.write_at(&frame(&payload), log.end).unwrap();
        log.end += frame(&payload).len() as u64;
        log.append(&record(3), true).unwrap();
        drop(log);
        let before = sim.read(Path::new("/log")).unwrap();
        let error = Log::open(&sim, Path::new("/log")).err().unwrap();
        assert!(format!("{error:#}").contains("cannot be read"), "{error:#}");
        assert_eq!(sim.read(Path::new("/log")).unwrap(), before);
    }

    /// The half of a record that a failed write left is cut off, so the records
    /// appended after it are replayed.
    #[test]
    fn a_failed_write_is_cut_off() {
        let (sim, mut log) = simulated();
        log.append(&record(1), true).unwrap();
        sim.fail_after(1);
        assert!(log.append(&record(2), true).is_err());
        log.append(&record(3), true).unwrap();
        drop(log);
        assert_eq!(lsns(&sim, Path::new("/log")), [1, 3]);
    }

    /// A log that cannot cut off a failed write takes no more records.
    #[test]
    fn a_write_that_cannot_be_cut_off_fails_the_log() {
        let (sim, mut log) = simulated();
        log.append(&record(1), true).unwrap();
        // The write, then the cut.
        sim.fail(1, 2);
        assert!(log.append(&record(2), true).is_err());
        sim.clear_failure();
        let error = log.append(&record(3), true).err().unwrap();
        assert!(error.to_string().contains("no more commits"), "{error}");
        drop(log);
        assert_eq!(lsns(&sim, Path::new("/log")), [1]);
    }

    /// A failed sync fails that log alone, and the other pending logs are still synced
    /// and can be pending again.
    #[test]
    fn a_failed_sync_fails_its_log_alone() {
        let (good_disk, mut good) = simulated();
        let (bad_disk, mut bad) = simulated();
        good.append(&record(1), false).unwrap();
        bad.append(&record(1), false).unwrap();
        for log in [&good, &bad] {
            log.shared.pending.store(true, Ordering::SeqCst);
        }
        bad_disk.fail_after(1);
        PENDING
            .lock()
            .unwrap()
            .extend([bad.shared.clone(), good.shared.clone()]);
        assert!(sync_pending().is_err());
        assert!(bad.shared.failed.load(Ordering::SeqCst));
        assert!(!good.shared.failed.load(Ordering::SeqCst));
        assert!(!good.shared.pending.load(Ordering::SeqCst));
        assert!(!PENDING.lock().unwrap().iter().any(|log| Arc::ptr_eq(log, &good.shared)));
        good.append(&record(2), true).unwrap();
        assert!(bad.append(&record(2), true).is_err());
        drop(good_disk);
    }

    /// A sync that fails as a commit's own fails the log.
    #[test]
    fn a_failed_sync_of_a_commit_fails_the_log() {
        let (sim, mut log) = simulated();
        log.append(&record(1), true).unwrap();
        // The write, then the sync.
        sim.fail_after(2);
        assert!(log.append(&record(2), true).is_err());
        assert!(log.shared.failed.load(Ordering::SeqCst));
    }
}

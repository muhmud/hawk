//! Archives of a store's log: the closed segments a store gives its archiver, copied by
//! `copy_to()`, and read back with `Logs` without the store.
//!
//! Glossary:
//!   source   where `Logs` looks for segments: a file, or a directory, which it walks
//!            whole, e.g. `/backups/shop` or `/backups/shop/**`
//!   run      segments whose LSNs follow on without a gap, e.g. LSN 1 – 9 000
//!   gap      LSNs that no segment holds between two runs, e.g. LSN 9 001 – 12 000.
//!            A read that crosses one fails, naming it
//!
//! NOTE: `Archived::at()` and `Archived::history()` replay from LSN 1, so they need
//! the segments from the store's start.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};

use super::codec;
use super::disk::{Disk, Real};
use super::log::{self, Described, Kind, Placed, Tx};
use super::{Position, Store};
use crate::value::Value;

/// A row with its fields named, as `log::Change` gives it.
type Named = Vec<(String, Value<'static>)>;

/// Copies the segment `segment` on `disk` into `destination`, a directory, under
/// `Described::name()`. `{yyyy}`, `{mm}` and `{dd}` in `destination` are the date of
/// the segment's first record, and `{store}` is the store's id. The copy is synced
/// before it takes its name, and a copy of the same size that is there already is
/// kept. Gives the copy's path.
pub fn copy_to(destination: &str, segment: &Described, disk: &dyn Disk) -> Result<PathBuf> {
    let date = jiff::Timestamp::from_microsecond(segment.first.1)?;
    let directory = destination
        .replace("{yyyy}", &date.strftime("%Y").to_string())
        .replace("{mm}", &date.strftime("%m").to_string())
        .replace("{dd}", &date.strftime("%d").to_string())
        .replace("{store}", &format!("{:032x}", segment.store));
    let directory = PathBuf::from(directory);
    std::fs::create_dir_all(&directory).with_context(|| format!("cannot make {}", directory.display()))?;
    let target = directory.join(segment.name());
    if std::fs::metadata(&target).is_ok_and(|found| found.len() == segment.size) {
        return Ok(target);
    }
    let bytes = disk.read(&segment.path)?;
    let temporary = directory.join(format!("{}.tmp", segment.name()));
    let real = Real;
    let file = real.open(&temporary)?;
    file.set_len(0)?;
    file.write_at(&bytes, 0)?;
    file.sync(true)?;
    drop(file);
    real.rename(&temporary, &target)?;
    real.sync_dir(&directory)?;
    Ok(target)
}

/// A segment that `Logs` found, and the disk it is on.
#[derive(Clone)]
struct Found {
    disk: Arc<dyn Disk>,
    described: Described,
}

/// The segments of one store that the sources hold, in LSN order, each LSN once.
pub struct Archived {
    pub store: u128,
    segments: Vec<Found>,
}

/// The segments that sources hold, by store; see the glossary.
pub struct Logs {
    pub stores: Vec<Archived>,
}

impl Logs {
    /// The segments in `sources`, and in the log of `live` when it is given. A file
    /// named `.log` that is not a segment is passed over, so a source can hold other
    /// logs.
    pub fn open(sources: &[String], live: Option<&Store>) -> Result<Logs> {
        let mut found: Vec<Found> = Vec::new();
        let disk: Arc<dyn Disk> = Arc::new(Real);
        for source in sources {
            let root = source.trim_end_matches("**").trim_end_matches('/');
            let root = if root.is_empty() { "/" } else { root };
            let mut paths = Vec::new();
            walk(Path::new(root), &mut paths).with_context(|| format!("cannot read {source}"))?;
            for path in paths {
                let bytes = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
                match log::describe(&path, &bytes) {
                    Ok(described) => found.push(Found {
                        disk: disk.clone(),
                        described,
                    }),
                    Err(_) if path.extension().is_some_and(|extension| extension == "log") => {}
                    Err(error) => return Err(error),
                }
            }
        }
        if let Some(store) = live {
            if let Some((disk, placed)) = store.segments() {
                for placed in placed {
                    let bytes = disk.read(&placed.path)?;
                    let described = log::describe(&placed.path, &bytes)?;
                    found.push(Found {
                        disk: disk.clone(),
                        described,
                    });
                }
            }
        }
        let mut stores: BTreeMap<u128, Vec<Found>> = BTreeMap::new();
        for segment in found {
            stores.entry(segment.described.store).or_default().push(segment);
        }
        let stores = stores
            .into_iter()
            .map(|(store, mut segments)| {
                segments.sort_by_key(|segment| (segment.described.first.0, u64::MAX - segment.described.last.0));
                segments.dedup_by_key(|segment| segment.described.first.0);
                // A segment with no records says nothing a reader needs.
                segments.retain(|segment| segment.described.last.0 >= segment.described.first.0);
                Archived { store, segments }
            })
            .collect();
        Ok(Logs { stores })
    }

    /// What the sources hold, store by store: the runs and gaps, with their LSNs and
    /// times, as text.
    pub fn describe(&self) -> String {
        let time = |at: i64| {
            jiff::Timestamp::from_microsecond(at)
                .map(|at| at.strftime("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default()
        };
        let mut out = String::new();
        if self.stores.is_empty() {
            out.push_str("no segments\n");
        }
        for archived in &self.stores {
            out.push_str(&format!("store {:032x}\n", archived.store));
            let runs = archived.runs();
            for (at, run) in runs.iter().enumerate() {
                if at > 0 {
                    let previous = &runs[at - 1];
                    out.push_str(&format!(
                        "  gap   LSN {} – {}   {} – {}\n",
                        previous.last.0 + 1,
                        run.first.0 - 1,
                        time(previous.last.1),
                        time(run.first.1)
                    ));
                }
                out.push_str(&format!(
                    "  logs  LSN {} – {}   {} – {}   {} segments{}\n",
                    run.first.0,
                    run.last.0,
                    time(run.first.1),
                    time(run.last.1),
                    run.segments,
                    if run.first.0 == 1 {
                        ", from the store's start"
                    } else {
                        ""
                    }
                ));
            }
        }
        out
    }

    /// The one store whose segments the sources hold.
    pub fn one(&self) -> Result<&Archived> {
        match self.stores.as_slice() {
            [one] => Ok(one),
            [] => bail!("the sources hold no segments"),
            many => bail!(
                "the sources hold the logs of {} stores, {}; give the segments of one",
                many.len(),
                many.iter()
                    .map(|archived| format!("{:032x}", archived.store))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// A run of segments; see the glossary.
struct Run {
    first: (u64, i64),
    last: (u64, i64),
    segments: usize,
}

impl Archived {
    fn runs(&self) -> Vec<Run> {
        let mut runs: Vec<Run> = Vec::new();
        for segment in &self.segments {
            let described = &segment.described;
            match runs.last_mut() {
                Some(run) if described.first.0 <= run.last.0 + 1 => {
                    if described.last.0 > run.last.0 {
                        run.last = described.last;
                    }
                    run.segments += 1;
                }
                _ => runs.push(Run {
                    first: described.first,
                    last: described.last,
                    segments: 1,
                }),
            }
        }
        runs
    }

    /// The catalog entry of the table `name` in the last segment that names it.
    pub fn table(&self, name: &str) -> Result<log::Entry> {
        self.segments
            .iter()
            .rev()
            .find_map(|segment| {
                segment
                    .described
                    .catalog
                    .values()
                    .find(|entry| entry.name == name)
                    .cloned()
            })
            .ok_or_else(|| anyhow!("no segment names the table {name}"))
    }

    /// The LSN of the first record at `time` or after it, or one past the last.
    fn lsn_at(&self, time: i64) -> Result<u64> {
        for segment in &self.segments {
            let described = &segment.described;
            if described.last.1 < time {
                continue;
            }
            if described.first.1 >= time {
                return Ok(described.first.0);
            }
            let mut found = None;
            let placed = placed(described);
            log::transactions(&*segment.disk, &[placed], 0, u64::MAX, &mut |tx| {
                if tx.at >= time {
                    found = Some(tx.lsn);
                    return Ok(false);
                }
                Ok(true)
            })?;
            if let Some(lsn) = found {
                return Ok(lsn);
            }
        }
        Ok(self
            .segments
            .last()
            .map(|segment| segment.described.last.0 + 1)
            .unwrap_or(1))
    }

    /// The LSN that `position` names as a start, or, with `end`, as an end, as
    /// `Store::changes()` reads them.
    fn lsn(&self, position: Position, end: bool) -> Result<u64> {
        Ok(match (position, end) {
            (Position::Lsn(lsn), _) => lsn,
            (Position::Time(at), false) => self.lsn_at(at)?,
            (Position::Time(at), true) => self.lsn_at(at.saturating_add(1))? - 1,
        })
    }

    /// Gives `each` the transactions from `from` to `to`, both included, until it
    /// gives false. Without `from`, they start with the first the segments hold, and
    /// without `to`, they end with the last. Fails, naming the gap, if a gap is in
    /// the way.
    pub fn transactions(
        &self,
        from: Option<Position>,
        to: Option<Position>,
        each: &mut dyn FnMut(Tx) -> Result<bool>,
    ) -> Result<()> {
        let start = self
            .segments
            .first()
            .map(|segment| segment.described.first)
            .unwrap_or((1, 0));
        let from = match from {
            Some(position) => self.lsn(position, false)?,
            None => start.0,
        };
        let to = match to {
            Some(position) => self.lsn(position, true)?,
            None => self
                .segments
                .last()
                .map(|segment| segment.described.last.0)
                .unwrap_or(0),
        };
        if from < start.0 {
            bail!(
                "the segments start at LSN {}, so they lack LSN {from} – {}",
                start.0,
                start.0 - 1
            );
        }
        let mut next = from;
        for segment in &self.segments {
            let described = &segment.described;
            if described.last.0 < next || described.first.0 > to {
                continue;
            }
            if described.first.0 > next {
                bail!("the segments lack LSN {next} – {}", described.first.0 - 1);
            }
            let mut going = true;
            log::transactions(&*segment.disk, &[placed(described)], next, to, &mut |tx| {
                next = tx.lsn + 1;
                going = each(tx)?;
                Ok(going)
            })?;
            if !going || next > to {
                return Ok(());
            }
        }
        if next <= to {
            bail!("the segments lack LSN {next} – {to}");
        }
        Ok(())
    }

    /// Gives `each` the rows of the table `name` in key order as they were after every
    /// commit up to `position`, replayed from LSN 1, until it gives false.
    pub fn at(
        &self,
        position: Position,
        name: &str,
        each: &mut dyn FnMut(Vec<Value<'static>>) -> Result<bool>,
    ) -> Result<()> {
        let entry = self.table(name)?;
        let to = self.lsn(position, true)?;
        let mut rows: BTreeMap<Vec<u8>, Named> = BTreeMap::new();
        if to > 0 {
            self.transactions(Some(Position::Lsn(1)), Some(Position::Lsn(to)), &mut |tx| {
                for change in tx.changes.into_iter().filter(|change| change.table == name) {
                    let key = key(&change.key)?;
                    match change.after {
                        Some(after) => rows.insert(key, after),
                        None => rows.remove(&key),
                    };
                }
                Ok(true)
            })?;
        }
        for row in rows.into_values() {
            if !each(ordered(&entry.fields, &row))? {
                break;
            }
        }
        Ok(())
    }

    /// Gives `each` every version of every row of the table `name`, replayed from LSN
    /// 1: its fields, as `table()` names them, then `valid_from`, the time of the commit
    /// that wrote it, and `valid_to`, the time of the one that replaced or deleted it,
    /// or null for a row that is there still. A version is given once it is replaced,
    /// and the rows there still come last, in key order.
    pub fn history(&self, name: &str, each: &mut dyn FnMut(Vec<Value<'static>>) -> Result<bool>) -> Result<()> {
        let entry = self.table(name)?;
        let time = |at: i64| {
            jiff::Timestamp::from_microsecond(at)
                .map(|at| Value::Scalar(crate::scalar::Scalar::Timestamp(at)))
                .unwrap_or(Value::Null)
        };
        let version = |row: &[(String, Value<'static>)], from: i64, to: Option<i64>| {
            let mut values = ordered(&entry.fields, row);
            values.push(time(from));
            values.push(to.map(time).unwrap_or(Value::Null));
            values
        };
        let mut rows: BTreeMap<Vec<u8>, (Named, i64)> = BTreeMap::new();
        let mut going = true;
        self.transactions(Some(Position::Lsn(1)), None, &mut |tx| {
            for change in tx.changes.into_iter().filter(|change| change.table == name) {
                let key = key(&change.key)?;
                let replaced = match change.after {
                    Some(after) => rows.insert(key, (after, tx.at)),
                    None => rows.remove(&key),
                };
                if let (Some((row, from)), true) = (replaced, change.kind != Kind::Insert) {
                    going = each(version(&row, from, Some(tx.at)))?;
                    if !going {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        })?;
        if going {
            for (row, from) in rows.into_values() {
                if !each(version(&row, from, None))? {
                    break;
                }
            }
        }
        Ok(())
    }
}

/// Every file under `path` whose name ends in `.hlog` or `.log`, or `path` itself if it
/// is a file.
fn walk(path: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if !path.is_dir() {
        std::fs::metadata(path)?;
        out.push(path.to_path_buf());
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(path)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "hlog" || extension == "log")
        {
            out.push(path);
        }
    }
    Ok(())
}

/// The segment `described`, as `log::transactions()` takes it.
fn placed(described: &Described) -> Placed {
    Placed {
        path: described.path.clone(),
        first: described.first.0,
        at: described.first.1,
        last: described.last,
    }
}

/// The bytes that order the key `key`, whose values are in the order of the table's
/// key fields.
fn key(key: &[(String, Value<'static>)]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for (_, value) in key {
        codec::key(&mut out, value)?;
    }
    Ok(out)
}

/// The values of `row` in the order of `fields`, with null for a field it lacks.
fn ordered(fields: &[String], row: &[(String, Value<'static>)]) -> Vec<Value<'static>> {
    fields
        .iter()
        .map(|field| {
            row.iter()
                .find(|(name, _)| name == field)
                .map(|(_, value)| value.clone())
                .unwrap_or(Value::Null)
        })
        .collect()
}

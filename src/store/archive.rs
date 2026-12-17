//! Archives of a store's log: the closed segments a store gives its archiver, copied by
//! `copy_to()`, and read back with `Logs` without the store.
//!
//! Glossary:
//!   source   where `Logs` looks for segments and bases: a file, or a directory, which
//!            it walks whole, e.g. `/backups/shop` or `/backups/shop/**`. A base is
//!            not walked into; see `base`
//!   run      segments whose LSNs follow on without a gap, e.g. LSN 1 – 9 000
//!   gap      LSNs that no segment holds between two runs, e.g. LSN 9 001 – 12 000.
//!            A read that crosses one fails, naming it
//!
//! A replay starts from the latest base at or before where it goes, or from LSN 1 when
//! there is none, so it needs the segments from there on; see `Archived::needed()`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};

use super::base::{self, Base};
use super::codec;
use super::disk::{Disk, Real};
use super::log::{self, Described, Kind, Placed, Tx};
use super::remote::{self, Remote};
use super::{Position, Store};
use crate::value::Value;

/// A row with its fields named, as `log::Change` gives it.
type Named = Vec<(String, Value<'static>)>;

/// Copies the segment `segment` on `disk` into `destination`, a directory or a url of
/// an object store, under `Described::name()`. `{yyyy}`, `{mm}` and `{dd}` in
/// `destination` are the date of the segment's first record, and `{store}` is the
/// store's id. A copy on disk is synced before it takes its name, and an object is
/// written whole. A copy of the same size that is there already is kept. Gives where
/// the copy is.
pub fn copy_to(destination: &str, segment: &Described, disk: &dyn Disk) -> Result<String> {
    let directory = expand(destination, segment.store, segment.first.1)?;
    if let Some((remote, prefix)) = remote::parse(&directory)? {
        let target = match prefix.is_empty() {
            true => segment.name(),
            false => format!("{prefix}/{}", segment.name()),
        };
        if remote
            .size_of(Path::new(&target))
            .is_ok_and(|size| size == segment.size)
        {
            return Ok(remote.url(&target));
        }
        remote.put(&target, disk.read(&segment.path)?)?;
        return Ok(remote.url(&target));
    }
    let directory = PathBuf::from(directory);
    std::fs::create_dir_all(&directory).with_context(|| format!("cannot make {}", directory.display()))?;
    let target = directory.join(segment.name());
    if std::fs::metadata(&target).is_ok_and(|found| found.len() == segment.size) {
        return Ok(target.to_string_lossy().into_owned());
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
    Ok(target.to_string_lossy().into_owned())
}

/// `destination` with `{yyyy}`, `{mm}` and `{dd}` as the date of the time `at`, and
/// `{store}` as the store's id `store`.
pub fn expand(destination: &str, store: u128, at: i64) -> Result<String> {
    let date = jiff::Timestamp::from_microsecond(at)?;
    Ok(destination
        .replace("{yyyy}", &date.strftime("%Y").to_string())
        .replace("{mm}", &date.strftime("%m").to_string())
        .replace("{dd}", &date.strftime("%d").to_string())
        .replace("{store}", &format!("{store:032x}")))
}

/// Removes the archived segment or base at `location`, a path or a url of an object
/// store, as `Archived::needed()` names them.
pub fn remove(location: &str) -> Result<()> {
    let Some((remote, key)) = remote::parse(location)? else {
        let path = Path::new(location);
        return match path.is_dir() {
            true => std::fs::remove_dir_all(path),
            false => std::fs::remove_file(path),
        }
        .with_context(|| format!("cannot remove {location}"));
    };
    if key.ends_with(".base") {
        // `base.json` goes first, so a base that is partly removed is not one.
        let mut objects = remote.walk(&key)?;
        objects.sort_by_key(|(object, _)| !object.ends_with(base::DESCRIPTION));
        for (object, _) in objects {
            remote
                .remove(Path::new(&object))
                .with_context(|| format!("cannot remove {}", remote.url(&object)))?;
        }
        return Ok(());
    }
    remote
        .remove(Path::new(&key))
        .with_context(|| format!("cannot remove {location}"))
}

/// A segment that `Logs` found, and the disk it is on.
#[derive(Clone)]
struct Found {
    disk: Arc<dyn Disk>,
    described: Described,
    /// The object store `disk` is, if it is one, for naming the segment.
    remote: Option<Remote>,
}

impl Found {
    /// Where the segment is: its url in an object store, or its path.
    fn location(&self) -> String {
        let path = self.described.path.to_string_lossy();
        match &self.remote {
            Some(remote) => remote.url(&path),
            None => path.into_owned(),
        }
    }
}

/// The segments and bases of one store that the sources hold, in LSN order, each LSN
/// once.
pub struct Archived {
    pub store: u128,
    segments: Vec<Found>,
    bases: Vec<Base>,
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
        let mut bases: Vec<Base> = Vec::new();
        let disk: Arc<dyn Disk> = Arc::new(Real);
        for source in sources {
            if let Some((remote, prefix)) = remote::parse(source.trim_end_matches("**"))? {
                let objects = remote.walk(&prefix)?;
                let shared: Arc<dyn Disk> = Arc::new(remote.clone());
                for (key, _) in &objects {
                    let path = Path::new(key);
                    if let Some(directory) = key.strip_suffix("/base.json") {
                        if directory.ends_with(".base") {
                            bases.extend(base::open_on(&remote, directory)?);
                        }
                        continue;
                    }
                    if !(key.ends_with(".hlog") || key.ends_with(".log")) || key.contains(".base/") {
                        continue;
                    }
                    match log::describe_on(&*shared, path) {
                        Ok(described) => found.push(Found {
                            disk: shared.clone(),
                            described,
                            remote: Some(remote.clone()),
                        }),
                        Err(_) if key.ends_with(".log") => {}
                        Err(error) => return Err(error.context(remote.url(key))),
                    }
                }
                continue;
            }
            let root = source.trim_end_matches("**").trim_end_matches('/');
            let root = if root.is_empty() { "/" } else { root };
            let mut paths = Vec::new();
            walk(Path::new(root), &mut paths, &mut bases).with_context(|| format!("cannot read {source}"))?;
            for path in paths {
                match log::describe_on(&*disk, &path) {
                    Ok(described) => found.push(Found {
                        disk: disk.clone(),
                        described,
                        remote: None,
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
                        remote: None,
                    });
                }
            }
        }
        let mut stores: BTreeMap<u128, (Vec<Found>, Vec<Base>)> = BTreeMap::new();
        for segment in found {
            stores.entry(segment.described.store).or_default().0.push(segment);
        }
        for base in bases {
            stores.entry(base.store).or_default().1.push(base);
        }
        let stores = stores
            .into_iter()
            .map(|(store, (mut segments, mut bases))| {
                segments.sort_by_key(|segment| (segment.described.first.0, u64::MAX - segment.described.last.0));
                segments.dedup_by_key(|segment| segment.described.first.0);
                // A segment with no records says nothing a reader needs.
                segments.retain(|segment| segment.described.last.0 >= segment.described.first.0);
                bases.sort_by_key(|base| base.lsn);
                bases.dedup_by_key(|base| base.lsn);
                Archived { store, segments, bases }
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
            if !archived.bases.is_empty() {
                let bases: Vec<String> = archived
                    .bases
                    .iter()
                    .map(|base| format!("{} (LSN {})", time(base.at), base.lsn))
                    .collect();
                out.push_str(&format!("  bases {}\n", bases.join(", ")));
            }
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
            for run in &runs {
                if let Some(from) = archived.start(run) {
                    out.push_str(&format!(
                        "  restorable to any time in {} – {}\n",
                        time(from),
                        time(run.last.1)
                    ));
                }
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
    /// The time from which `run` can be replayed: its first, if it starts at LSN 1, or
    /// that of the earliest base it carries on from.
    fn start(&self, run: &Run) -> Option<i64> {
        if run.first.0 == 1 {
            return Some(run.first.1);
        }
        self.bases
            .iter()
            .find(|base| base.lsn + 1 >= run.first.0 && base.lsn <= run.last.0)
            .map(|base| base.at)
    }

    /// The base a replay to the LSN `to` starts from: the latest at or before it, if
    /// there is one.
    fn base(&self, to: u64) -> Option<&Base> {
        self.bases.iter().rev().find(|base| base.lsn <= to)
    }

    /// The bases and segments that a replay to any time from `from` on needs, and those
    /// it does not: the base it starts from and the segments after it, and newer
    /// bases. The rest are not needed. Deleting them is the caller's choice.
    pub fn needed(&self, from: Position) -> Result<(Vec<String>, Vec<String>)> {
        let to = self.lsn(from, true)?;
        let start = match self.base(to) {
            Some(base) => base.lsn,
            None if self
                .segments
                .first()
                .is_some_and(|segment| segment.described.first.0 == 1) =>
            {
                0
            }
            None => bail!("no base is at or before LSN {to}, and the segments do not start at LSN 1"),
        };
        let (mut needed, mut unneeded) = (Vec::new(), Vec::new());
        for base in &self.bases {
            match base.lsn >= start {
                true => needed.push(base.location()),
                false => unneeded.push(base.location()),
            }
        }
        for segment in &self.segments {
            match segment.described.last.0 > start {
                true => needed.push(segment.location()),
                false => unneeded.push(segment.location()),
            }
        }
        Ok((needed, unneeded))
    }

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

    /// The catalog entry of the table `name` as the last segment leaves it, or as the
    /// last segment that names it or the last base that has it gives it.
    pub fn table(&self, name: &str) -> Result<log::Entry> {
        let mut declared = None;
        if let Some(last) = self.segments.last() {
            let (first, to) = (last.described.first.0, last.described.last.0);
            self.transactions(Some(Position::Lsn(first)), Some(Position::Lsn(to)), &mut |tx| {
                for change in tx.changes.into_iter().filter(|change| change.table == name) {
                    if let Some(entry) = change.declared {
                        declared = Some(entry);
                    }
                }
                Ok(true)
            })?;
        }
        if let Some(entry) = declared {
            return Ok(entry);
        }
        let logged = self.segments.iter().rev().find_map(|segment| {
            segment
                .described
                .catalog
                .values()
                .find(|entry| entry.name == name)
                .cloned()
        });
        let based = || {
            self.bases.iter().rev().find_map(|base| {
                let table = base.tables.iter().find(|table| table.name == name)?;
                Some(log::Entry {
                    name: table.name.clone(),
                    fields: table.fields.clone(),
                    key: table.key.clone(),
                    shape: table.shape.to_string(),
                })
            })
        };
        logged
            .or_else(based)
            .ok_or_else(|| anyhow!("no segment or base names the table {name}"))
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
    /// commit up to `position`, replayed from the latest base before it, or from LSN 1,
    /// until it gives false.
    pub fn at(
        &self,
        position: Position,
        name: &str,
        each: &mut dyn FnMut(Vec<Value<'static>>) -> Result<bool>,
    ) -> Result<()> {
        let entry = self.table(name)?;
        let to = self.lsn(position, true)?;
        let mut rows: BTreeMap<Vec<u8>, Named> = BTreeMap::new();
        let mut from = 1;
        if let Some(base) = self.base(to) {
            from = base.lsn + 1;
            base.rows(name, &mut |row| {
                let named: Named = entry.fields.iter().cloned().zip(row).collect();
                rows.insert(key(&keyed(&entry.key, &named))?, named);
                Ok(true)
            })?;
        }
        if to >= from {
            self.transactions(Some(Position::Lsn(from)), Some(Position::Lsn(to)), &mut |tx| {
                for change in tx.changes.into_iter().filter(|change| change.table == name) {
                    // A migration's rows follow it as inserts.
                    if change.kind == Kind::Migrate {
                        rows.clear();
                    }
                    if !change.of_row() {
                        continue;
                    }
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

    /// Gives `each` every version of every row of the table `name`, replayed from LSN 1,
    /// or from the earliest base the segments carry on from: its fields, as `table()`
    /// names them, then `valid_from`, the time of the commit that wrote it, and
    /// `valid_to`, the time of the one that replaced or deleted it, or null for a row
    /// that is there still. A row of the base is valid from the base's time, as the
    /// base does not say when it was written. A version is given once it is replaced,
    /// and the rows there still come last, in key order.
    pub fn history(&self, name: &str, each: &mut dyn FnMut(Vec<Value<'static>>) -> Result<bool>) -> Result<()> {
        let entry = self.table(name)?;
        let first = self
            .segments
            .first()
            .map(|segment| segment.described.first.0)
            .unwrap_or(1);
        let base = match first {
            1 => None,
            _ => Some(self.bases.iter().find(|base| base.lsn + 1 >= first).ok_or_else(|| {
                anyhow!(
                    "the segments start at LSN {first}, and no base is at or after LSN {}",
                    first - 1
                )
            })?),
        };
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
        if let Some(base) = base {
            base.rows(name, &mut |row| {
                let named: Named = entry.fields.iter().cloned().zip(row).collect();
                rows.insert(key(&keyed(&entry.key, &named))?, (named, base.at));
                Ok(true)
            })?;
        }
        let from = base.map(|base| base.lsn + 1).unwrap_or(1);
        let mut going = true;
        self.transactions(Some(Position::Lsn(from)), None, &mut |tx| {
            for change in tx.changes.into_iter().filter(|change| change.table == name) {
                // A migration ends every version, and its rows follow as inserts.
                if change.kind == Kind::Migrate {
                    for (row, from) in std::mem::take(&mut rows).into_values() {
                        going = each(version(&row, from, Some(tx.at)))?;
                        if !going {
                            return Ok(false);
                        }
                    }
                }
                if !change.of_row() {
                    continue;
                }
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
/// is a file, and every base under it.
fn walk(path: &Path, out: &mut Vec<PathBuf>, bases: &mut Vec<Base>) -> Result<()> {
    if !path.is_dir() {
        std::fs::metadata(path)?;
        out.push(path.to_path_buf());
        return Ok(());
    }
    if let Some(found) = base::open(path)? {
        bases.push(found);
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(path)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out, bases)?;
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

/// The key fields `names` of `row`, in their order.
fn keyed(names: &[String], row: &Named) -> Named {
    names
        .iter()
        .map(|name| {
            let value = row
                .iter()
                .find(|(field, _)| field == name)
                .map(|(_, value)| value.clone());
            (name.clone(), value.unwrap_or(Value::Null))
        })
        .collect()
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

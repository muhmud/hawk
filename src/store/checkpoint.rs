//! Checkpoints, which write the pages that changed on another thread while the program
//! goes on.
//!
//! Glossary:
//!   begin    what the program's thread does first: it lists the pages to write, as they
//!            are at one LSN, and makes the manifest of that LSN
//!   work     the writing of the pages and the manifest, which touches nothing of the store
//!            but its files
//!   land     what the program's thread does once the work is done: each page written is
//!            clean, unless it has changed since, and the log's records up to the LSN go
//!   fresh    a checkpoint that compacts: it writes every page into a new data file
//!   hole     where the manifest names a page that has no place until it is written
//!
//! One checkpoint runs at a time. A page is never changed while the work holds it, as a
//! write copies a page that something else holds; see `Tree::writable()`.
//!
//! NOTE: until a checkpoint lands, the files may be ahead of the store: the manifest may name
//! a data file that `Files::data` does not. What reads the manifest, or puts pages of the
//! data file into a table, calls `Store::landed()` first.

use std::any::Any;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;

use anyhow::{anyhow, Context, Result};

use super::disk::{Disk, Handle};
use super::{codec, dirty_limit, log, now, Files, Page, Place, Slot, Store, Table, MAGIC};
use crate::blocks::cache;

/// The bytes of a data file that a compaction would save, besides as many as it keeps,
/// before one is worth it. Tests compact often.
const SLACK: u64 = if cfg!(test) { 16 << 10 } else { 4 << 20 };

/// How much is written between syncs of the data file. A commit's sync of the log waits for
/// what the disk has been given, so this bounds how long.
const SYNCED: u64 = 4 << 20;

/// The dirty pages past which a commit waits for the checkpoint that runs: twice
/// `dirty_limit()`, or three quarters of `--memory` if that is less.
fn dirty_most() -> usize {
    (2 * dirty_limit()).min(cache::held().1 / 4 * 3)
}

/// A checkpoint that has begun and not landed.
pub(super) struct Checkpoint {
    /// The last commit it holds.
    lsn: u64,
    /// `Log::since()` as it began.
    logged: u64,
    /// Whose each page of the work is, in the same order.
    owners: Vec<Owner>,
}

/// Who does the work of a checkpoint.
pub(super) enum Doing {
    Thread(JoinHandle<Result<Written>>),
    /// Done by `Store::land()` when it waits.
    Held(Work),
}

enum Owner {
    /// A slot, and its page if that was dirty.
    ///
    /// NOTE: the slot is weak, as `Tree::writable()` counts a slot's owners.
    Slot(Weak<Slot>, Option<Arc<Page>>),
    /// A page of a table held for a declaration to come, by its place in `Kept::pages`.
    Kept(String, usize),
}

enum Source {
    Page(Arc<Page>),
    /// In the data file before this one.
    Moved(Place),
}

pub(super) struct Work {
    disk: Arc<dyn Disk>,
    directory: PathBuf,
    /// The data file, and its size.
    data: Arc<dyn Handle>,
    end: u64,
    /// The name of the new data file, if the checkpoint is fresh.
    fresh: Option<String>,
    pages: Vec<Source>,
    /// The manifest, and the position in it of each page's place, unless the store is in
    /// memory.
    manifest: Option<(Vec<u8>, Vec<usize>)>,
    /// The data files that nothing names once the work is done.
    old: Vec<PathBuf>,
}

/// What the work did, if it wrote every page.
pub(super) struct Written {
    places: Vec<Place>,
    /// The new data file, if the checkpoint is fresh.
    data: Option<(String, Arc<dyn Handle>)>,
    manifested: Result<()>,
}

impl Work {
    fn run(self) -> Result<Written> {
        let data = match self.fresh {
            Some(name) => {
                let file = self.disk.open(&self.directory.join(&name))?;
                file.set_len(0)?;
                Some((name, file))
            }
            None => None,
        };
        let (file, at) = match &data {
            Some((_, file)) => (file, 0),
            None => (&self.data, self.end),
        };
        let mut out = Writer::new(&**file, at);
        let mut places = Vec::with_capacity(self.pages.len());
        for page in self.pages {
            places.push(match page {
                Source::Page(page) => out.put(&log::frame(&page.encoded()))?,
                Source::Moved(place) => out.copy(&*self.data, place)?,
            });
        }
        out.flush()?;
        let manifested = match self.manifest {
            Some((mut manifest, holes)) => {
                file.sync(true)?;
                // The file's name is synced before a manifest can name it.
                if data.is_some() {
                    self.disk.sync_dir(&self.directory)?;
                }
                for (hole, place) in holes.into_iter().zip(&places) {
                    manifest[hole..hole + PLACE].copy_from_slice(&placed(*place));
                }
                write_manifest(&*self.disk, &self.directory, &manifest)
            }
            None => Ok(()),
        };
        if manifested.is_ok() {
            for old in self.old {
                let _ = self.disk.remove(&old);
            }
        }
        Ok(Written {
            places,
            data,
            manifested,
        })
    }
}

/// The bytes of a `Place` in a manifest.
const PLACE: usize = 12;

fn placed(place: Place) -> [u8; PLACE] {
    let mut bytes = [0; PLACE];
    bytes[..8].copy_from_slice(&place.offset.to_le_bytes());
    bytes[8..].copy_from_slice(&place.length.to_le_bytes());
    bytes
}

/// Writes `manifest` as the store's in `directory`, by a rename.
pub(super) fn write_manifest(disk: &dyn Disk, directory: &Path, manifest: &[u8]) -> Result<()> {
    let temporary = directory.join("manifest.tmp");
    let file = disk.open(&temporary)?;
    file.set_len(0)?;
    file.write_at(&log::frame(manifest), 0)?;
    file.sync(true)?;
    disk.rename(&temporary, &directory.join("manifest"))?;
    disk.sync_dir(directory)?;
    Ok(())
}

/// A page that a manifest names.
pub(super) enum Named<'a> {
    Slot(&'a Arc<Slot>),
    /// The page at a position of `Kept::pages`.
    Kept(&'a str, usize, Place),
}

impl Store {
    /// Writes the dirty pages and a manifest naming every page, then removes the
    /// segments of the log that `log::Settings` no longer keeps, and returns once it has.
    /// Does nothing while a transaction runs, or while the log holds changes to a table
    /// the program has not declared. A store in memory only writes its dirty pages, so
    /// that the run's cache can let them go.
    pub fn checkpoint(&self) -> Result<()> {
        let _turn = self.turn()?;
        self.landed();
        match self.can_checkpoint()? {
            true => self.write_pages(self.files.as_ref().is_some_and(|files| !files.memory)),
            false => Ok(()),
        }
    }

    /// Begins a checkpoint once the log or the dirty pages are large, lands one that is
    /// done, and waits for one that the commits have outrun. The dirty pages are only
    /// measured if `measured` is set.
    pub(super) fn keep_up(&self, measured: bool) -> Result<()> {
        let Some(files) = self.files.as_ref().filter(|_| !self.declaring.get()) else {
            return Ok(());
        };
        self.land(false)?;
        let logged = files.log.as_ref().map_or(0, |log| log.borrow().since());
        let dirty = if measured { self.dirty() } else { 0 };
        if self.checkpointing.borrow().is_some() {
            return match logged > 2 * self.options.log.checkpoint || dirty > dirty_most() {
                true => self.land(true),
                false => Ok(()),
            };
        }
        if logged <= self.options.log.checkpoint && dirty <= dirty_limit() {
            return Ok(());
        }
        if logged > 2 * self.options.log.checkpoint {
            self.settle()?;
        }
        match files.memory {
            true => self.checkpoint(),
            false => self.begin_checkpoint(),
        }
    }

    /// Whether `keep_up()` has something to do.
    pub(super) fn is_behind(&self, measured: bool) -> bool {
        let logged = match self.files.as_ref().and_then(|files| files.log.as_ref()) {
            Some(log) => log.borrow().since(),
            None => 0,
        };
        let dirty = if measured { self.dirty() } else { 0 };
        match self.checkpointing.borrow().as_ref() {
            Some((_, Doing::Thread(thread))) if thread.is_finished() => true,
            Some(_) => logged > 2 * self.options.log.checkpoint || dirty > dirty_most(),
            None => logged > self.options.log.checkpoint || dirty > dirty_limit(),
        }
    }

    /// Whether a checkpoint may begin; see `checkpoint()`.
    fn can_checkpoint(&self) -> Result<bool> {
        let Some(files) = self.files.as_ref().filter(|files| !files.read_only) else {
            return Ok(false);
        };
        if self.is_mirror() {
            self.complete()?;
        }
        self.settled();
        let waits = !self.unconfirmed.borrow().is_empty();
        let held = self.pending.borrow().values().any(|ops| !ops.is_empty()) || self.transaction.borrow().is_some();
        Ok(!waits && (files.memory || !held))
    }

    /// Begins a checkpoint that runs on another thread, unless one runs or none may begin.
    pub(super) fn begin_checkpoint(&self) -> Result<()> {
        let _turn = self.turn()?;
        if self.checkpointing.borrow().is_some() || !self.can_checkpoint()? {
            return Ok(());
        }
        if let Some(log) = self.files.as_ref().and_then(|files| files.log.as_ref()) {
            log.borrow_mut().roll()?;
        }
        let Some((checkpoint, work)) = self.begin(true)? else {
            return Ok(());
        };
        let doing = match work.disk.threaded() {
            true => {
                let thread = std::thread::Builder::new().name("hawk-checkpoint".to_string());
                Doing::Thread(thread.spawn(|| work.run())?)
            }
            false => Doing::Held(work),
        };
        *self.checkpointing.borrow_mut() = Some((checkpoint, doing));
        Ok(())
    }

    /// Writes the dirty pages, compacts the data file if it is large, and, with
    /// `durable`, syncs it, writes the manifest and empties the log.
    pub(super) fn write_pages(&self, durable: bool) -> Result<()> {
        self.landed();
        let Some((checkpoint, work)) = self.begin(durable)? else {
            return Ok(());
        };
        self.take_in(checkpoint, work.run())
    }

    /// Lands the checkpoint that runs, if one does and it is done. Waits for it with
    /// `wait`.
    pub(super) fn land(&self, wait: bool) -> Result<()> {
        let ready = match self.checkpointing.borrow().as_ref().map(|(_, doing)| doing) {
            Some(Doing::Thread(thread)) => wait || thread.is_finished(),
            Some(Doing::Held(_)) => wait,
            None => false,
        };
        if !ready {
            return Ok(());
        }
        let (checkpoint, doing) = self.checkpointing.borrow_mut().take().expect("a checkpoint runs");
        let written = match doing {
            Doing::Thread(thread) => thread.join().unwrap_or_else(|_| Err(anyhow!("its thread panicked"))),
            Doing::Held(work) => work.run(),
        };
        self.take_in(checkpoint, written)
    }

    /// Lands the checkpoint that runs, if one does, and warns if it failed. The store is
    /// then whole either way.
    pub(super) fn landed(&self) {
        if let (Err(error), Some(files)) = (self.land(true), &self.files) {
            warn(files, &error);
        }
    }

    /// Lists the pages that are to be written, and what writes them. Gives nothing for a
    /// store with no files.
    fn begin(&self, durable: bool) -> Result<Option<(Checkpoint, Work)>> {
        let Some(files) = &self.files else {
            return Ok(None);
        };
        let tables = self.tables.borrow();
        let (mut live, mut written) = (0u64, 0u64);
        for tree in tables.values().flat_map(|table| table.trees()) {
            for slot in tree.pages.borrow().values() {
                let held = slot.held();
                match (&held.dirty, &held.place) {
                    (Some(page), _) => written += page.bytes() as u64,
                    (None, place) => live += place.as_ref().map_or(0, |(place, _)| u64::from(place.length)),
                }
            }
        }
        for kept in self.kept.borrow().values() {
            live += kept.pages.iter().map(|(_, place)| u64::from(place.length)).sum::<u64>();
        }
        let (name, data) = files.data.borrow().clone();
        let end = data.size()?;
        let fresh = end + written > 2 * (live + written) + SLACK;
        let number: u64 = name.trim_start_matches("data.").parse().unwrap_or(0) + 1;
        let fresh = fresh.then(|| format!("data.{number}"));
        let mut old = files.old.borrow().clone();
        if fresh.is_some() {
            old.push(files.directory.join(&name));
        }
        let (mut owners, mut pages, mut holes) = (Vec::new(), Vec::new(), Vec::new());
        let manifest = self.manifest(fresh.as_ref().unwrap_or(&name), &tables, |page, at| {
            let (owner, source) = match page {
                Named::Slot(slot) => {
                    let dirty = slot.held().dirty.clone();
                    let source = match &dirty {
                        Some(page) => Source::Page(page.clone()),
                        None => Source::Moved(slot.place().expect("a clean page has a place")),
                    };
                    (Owner::Slot(Arc::downgrade(slot), dirty), source)
                }
                Named::Kept(name, position, place) => (Owner::Kept(name.to_string(), position), Source::Moved(place)),
            };
            if let (Source::Moved(place), None) = (&source, &fresh) {
                return *place;
            }
            owners.push(owner);
            pages.push(source);
            holes.push(at);
            Place { offset: 0, length: 0 }
        });
        let checkpoint = Checkpoint {
            lsn: self.lsn.get(),
            logged: files.log.as_ref().map_or(0, |log| log.borrow().since()),
            owners,
        };
        let work = Work {
            disk: files.disk.clone(),
            directory: files.directory.clone(),
            data,
            end,
            fresh,
            pages,
            manifest: durable.then_some((manifest, holes)),
            old,
        };
        Ok(Some((checkpoint, work)))
    }

    /// Takes in what the work of `checkpoint` did. Work that failed before every page was
    /// written leaves the store as it is, with its pages dirty.
    fn take_in(&self, checkpoint: Checkpoint, written: Result<Written>) -> Result<()> {
        let written = written?;
        let files = self.files.as_ref().expect("a checkpoint has files");
        let replaced = written.data.map(|data| {
            let (name, before) = std::mem::replace(&mut *files.data.borrow_mut(), data);
            files.old.borrow_mut().push(files.directory.join(name));
            before
        });
        let data = files.data.borrow().1.clone();
        let mut clean = Vec::new();
        let mut kept = self.kept.borrow_mut();
        for (owner, place) in checkpoint.owners.into_iter().zip(written.places) {
            match owner {
                Owner::Slot(slot, page) => {
                    let Some(slot) = slot.upgrade() else {
                        continue;
                    };
                    let mut held = slot.held();
                    held.place = Some((place, data.clone()));
                    let Some(page) = page else {
                        continue;
                    };
                    if held.dirty.as_ref().is_some_and(|now| Arc::ptr_eq(now, &page)) {
                        held.dirty = None;
                        clean.push((slot.id, page));
                    }
                }
                Owner::Kept(name, position) => {
                    if let Some(kept) = kept.get_mut(&name) {
                        kept.pages[position].1 = place;
                    }
                }
            }
        }
        drop(kept);
        // The last handle of a removed file frees its blocks, which takes a while. The slots
        // have let go of theirs above, so this is the last unless a version holds one.
        if let Some(before) = replaced.filter(|_| files.disk.threaded()) {
            std::thread::spawn(move || drop(before));
        }
        for (id, page) in clean {
            let bytes = page.bytes();
            cache::hold_page(id, page as Arc<dyn Any + Send + Sync>, bytes)?;
        }
        written.manifested?;
        files.old.borrow_mut().clear();
        match &files.log {
            Some(log) => log
                .borrow_mut()
                .checkpointed(checkpoint.lsn, now(), checkpoint.logged)
                .context("cannot remove a segment of the log"),
            None => Ok(()),
        }
    }

    /// The manifest of the store as it is now, with its pages in the data file `data`.
    /// `place` gives where each page is, and is told the position in the manifest that
    /// takes it.
    pub(super) fn manifest(
        &self,
        data: &str,
        tables: &BTreeMap<String, Arc<Table>>,
        mut place: impl FnMut(Named<'_>, usize) -> Place,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.lsn.get().to_le_bytes());
        out.extend_from_slice(&self.id.get().to_le_bytes());
        out.extend_from_slice(&self.time.get().to_le_bytes());
        codec::text(&mut out, data);
        let kept = self.kept.borrow();
        let trees: usize = tables.values().map(|table| table.trees().count()).sum();
        codec::varint(&mut out, (trees + kept.len()) as u64);
        let names = |out: &mut Vec<u8>, names: &[String]| {
            codec::varint(out, names.len() as u64);
            names.iter().for_each(|name| codec::text(out, name));
        };
        let mut page = |out: &mut Vec<u8>, first: &[u8], page: Named<'_>| {
            codec::varint(out, first.len() as u64);
            out.extend_from_slice(first);
            let place = place(page, out.len());
            out.extend_from_slice(&placed(place));
        };
        for (name, fields, tree) in tables.values().flat_map(|table| table.manifested()) {
            codec::text(&mut out, &name);
            names(&mut out, &fields);
            let pages = tree.pages.borrow();
            codec::varint(&mut out, pages.len() as u64);
            for (first, slot) in pages.iter() {
                page(&mut out, first, Named::Slot(slot));
            }
        }
        for (name, kept) in kept.iter() {
            codec::text(&mut out, name);
            names(&mut out, &kept.fields);
            codec::varint(&mut out, kept.pages.len() as u64);
            for (at, (first, place)) in kept.pages.iter().enumerate() {
                page(&mut out, first, Named::Kept(name, at, *place));
            }
        }
        let catalog = self.catalog.borrow();
        codec::varint(&mut out, catalog.len() as u64);
        for (name, known) in catalog.iter() {
            codec::text(&mut out, name);
            codec::varint(&mut out, known.id);
            names(&mut out, &known.fields);
            names(&mut out, &known.key);
            codec::text(&mut out, &known.shape);
            codec::varint(&mut out, known.migrated);
        }
        let readers = self.readers.borrow();
        codec::varint(&mut out, readers.len() as u64);
        for (name, lsn) in readers.iter() {
            codec::text(&mut out, name);
            codec::varint(&mut out, *lsn);
        }
        let terms = self.terms.borrow();
        codec::varint(&mut out, terms.len() as u64);
        for (term, first) in terms.iter() {
            codec::varint(&mut out, *term);
            codec::varint(&mut out, *first);
        }
        let prepared = self.prepared.borrow();
        codec::varint(&mut out, prepared.len() as u64);
        prepared.values().for_each(|held| log::prepared_of(&mut out, held));
        out
    }
}

/// Warns that a checkpoint of the store of `files` failed.
pub(super) fn warn(files: &Files, error: &anyhow::Error) {
    eprintln!(
        "hawk: warning: {}: cannot checkpoint, so the log keeps growing: {error:#}",
        files.directory.display()
    );
}

/// Writes frames to a data file from `at` on, a megabyte at a time.
struct Writer<'f> {
    file: &'f dyn Handle,
    at: u64,
    /// Where the file was last synced to.
    synced: u64,
    buffer: Vec<u8>,
}

impl<'f> Writer<'f> {
    fn new(file: &'f dyn Handle, at: u64) -> Writer<'f> {
        Writer {
            file,
            at,
            synced: at,
            buffer: Vec::with_capacity(1 << 20),
        }
    }

    /// Adds `bytes`, and gives where they will be.
    fn put(&mut self, bytes: &[u8]) -> Result<Place> {
        let place = Place {
            offset: self.at + self.buffer.len() as u64,
            length: bytes.len() as u32,
        };
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= 1 << 20 {
            self.flush()?;
        }
        Ok(place)
    }

    /// Adds the frame at `place` in `file`, and gives where it will be.
    fn copy(&mut self, file: &dyn Handle, place: Place) -> Result<Place> {
        let start = self.buffer.len();
        self.buffer.resize(start + place.length as usize, 0);
        file.read_at(&mut self.buffer[start..], place.offset)?;
        let moved = Place {
            offset: self.at + start as u64,
            length: place.length,
        };
        if self.buffer.len() >= 1 << 20 {
            self.flush()?;
        }
        Ok(moved)
    }

    fn flush(&mut self) -> Result<()> {
        self.file.write_at(&self.buffer, self.at)?;
        self.at += self.buffer.len() as u64;
        if self.at >= self.synced + SYNCED {
            self.file.sync(false)?;
            self.synced = self.at;
        }
        self.buffer.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::dirty_limit_of;

    #[test]
    fn dirty_pages_take_a_part_of_the_memory() {
        let mb = 1 << 20;
        let limits = [32, 512, 1024, 4096, 16384].map(|memory| dirty_limit_of(memory * mb) / mb);
        assert_eq!(limits, [16, 64, 128, 512, 1024]);
    }
}

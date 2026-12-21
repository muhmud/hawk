//! The files and directories a store uses, behind `Disk`, so that a test can fail any
//! operation and crash between any two; see `Sim`.
//!
//! Glossary:
//!   synced   what a crash keeps: a file's bytes once `Handle::sync()` returns, and
//!            the names in a directory once `Disk::sync_dir()` returns
//!   crash    `Sim::crashed()`, which keeps what is synced, and of what is not, a part
//!            that a real disk might have written, e.g. a prefix of an append
//!   failure  an operation of a `Sim` that a test chose to fail; a write writes half of
//!            its bytes first

use std::any::Any;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

/// An open file, read and written at offsets.
pub trait Handle: Send + Sync {
    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<()>;
    fn size(&self) -> io::Result<u64>;
    fn set_len(&self, length: u64) -> io::Result<()>;
    /// Gives the file blocks for its first `length` bytes, which grows it with zeros. It does
    /// nothing off Linux.
    fn allocate(&self, length: u64) -> io::Result<()>;
    /// Writes zeros from `start` to `end`, so that a sync of a later write there need not also
    /// record new blocks or a new size.
    fn write_zeros(&self, start: u64, end: u64) -> io::Result<()> {
        self.write_at(&vec![0; end.saturating_sub(start) as usize], start)
    }
    /// Waits until the bytes are synced. With `size`, the file's size is synced too.
    fn sync(&self, size: bool) -> io::Result<()>;
}

/// The directories a store's files are in.
pub trait Disk: Send + Sync {
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    /// The file at `path`, made empty if there is none.
    fn open(&self, path: &Path) -> io::Result<Arc<dyn Handle>>;
    fn exists(&self, path: &Path) -> bool;
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// The bytes of the file at `path` from `start` to `end`, or to its end. An object
    /// store fetches only those.
    fn read_range(&self, path: &Path, start: u64, end: Option<u64>) -> io::Result<Vec<u8>> {
        let bytes = self.read(path)?;
        let end = end.map(|end| end as usize).unwrap_or(bytes.len()).min(bytes.len());
        Ok(bytes.get(start as usize..end).unwrap_or_default().to_vec())
    }
    /// The size of the file at `path`.
    fn size_of(&self, path: &Path) -> io::Result<u64> {
        self.read(path).map(|bytes| bytes.len() as u64)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&self, path: &Path) -> io::Result<()>;
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;
    /// The names of the files in the directory `path`.
    fn list(&self, path: &Path) -> io::Result<Vec<String>>;
    /// Waits until the names in the directory `path` are synced.
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
    /// Locks the file at `path` against other processes until what it gives is dropped,
    /// or fails if one holds it.
    fn lock(&self, path: &Path) -> io::Result<Box<dyn Any + Send + Sync>>;
    /// Whether a checkpoint is written on a thread of its own. If not, it is written when
    /// the store waits for it, so that the order of operations is a test's.
    fn threaded(&self) -> bool {
        true
    }
}

/// The disk of the system.
pub struct Real;

impl Handle for File {
    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        self.read_exact_at(bytes, offset)
    }

    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<()> {
        self.write_all_at(bytes, offset)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn set_len(&self, length: u64) -> io::Result<()> {
        File::set_len(self, length)
    }

    fn allocate(&self, length: u64) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: the descriptor is this open file's.
            let failed = unsafe { libc::posix_fallocate(self.as_raw_fd(), 0, length as libc::off_t) };
            if failed != 0 {
                return Err(io::Error::from_raw_os_error(failed));
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = length;
        Ok(())
    }

    fn sync(&self, size: bool) -> io::Result<()> {
        match size {
            true => self.sync_all(),
            false => self.sync_data(),
        }
    }
}

impl Disk for Real {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn open(&self, path: &Path) -> io::Result<Arc<dyn Handle>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(Arc::new(file))
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn read_range(&self, path: &Path, start: u64, end: Option<u64>) -> io::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        let end = end.unwrap_or(size).min(size);
        let mut bytes = vec![0; end.saturating_sub(start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn size_of(&self, path: &Path) -> io::Result<u64> {
        std::fs::metadata(path).map(|found| found.len())
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_dir_all(path)
    }

    fn list(&self, path: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        Ok(names)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        File::open(path)?.sync_all()
    }

    fn lock(&self, path: &Path) -> io::Result<Box<dyn Any + Send + Sync>> {
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
        file.try_lock().map_err(|_| io::Error::other("locked"))?;
        Ok(Box::new(file))
    }
}

/// Files held in memory, which last as long as it does, for the log of a store in
/// memory. A sync does nothing, and `allocate()` and `write_zeros()` do not grow a file.
#[derive(Default)]
pub struct Memory {
    files: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, Arc<MemoryFile>>>,
}

#[derive(Default)]
struct MemoryFile {
    bytes: std::sync::Mutex<Vec<u8>>,
}

impl Memory {
    fn files(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<std::path::PathBuf, Arc<MemoryFile>>> {
        self.files.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl MemoryFile {
    fn bytes(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        self.bytes.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Handle for MemoryFile {
    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        let held = self.bytes();
        let part = held
            .get(offset as usize..offset as usize + bytes.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        bytes.copy_from_slice(part);
        Ok(())
    }

    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<()> {
        let mut held = self.bytes();
        let end = offset as usize + bytes.len();
        if held.len() < end {
            held.resize(end, 0);
        }
        held[offset as usize..end].copy_from_slice(bytes);
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.bytes().len() as u64)
    }

    fn set_len(&self, length: u64) -> io::Result<()> {
        self.bytes().resize(length as usize, 0);
        Ok(())
    }

    fn allocate(&self, _length: u64) -> io::Result<()> {
        Ok(())
    }

    fn write_zeros(&self, _start: u64, _end: u64) -> io::Result<()> {
        Ok(())
    }

    fn sync(&self, _size: bool) -> io::Result<()> {
        Ok(())
    }
}

impl Disk for Memory {
    fn create_dir_all(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    fn open(&self, path: &Path) -> io::Result<Arc<dyn Handle>> {
        let file = self.files().entry(path.to_path_buf()).or_default().clone();
        Ok(file)
    }

    fn exists(&self, path: &Path) -> bool {
        self.files().contains_key(path)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let file = self.files().get(path).cloned().ok_or(io::ErrorKind::NotFound)?;
        let bytes = file.bytes().clone();
        Ok(bytes)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut files = self.files();
        let file = files.remove(from).ok_or(io::ErrorKind::NotFound)?;
        files.insert(to.to_path_buf(), file);
        Ok(())
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        self.files()
            .remove(path)
            .map(|_| ())
            .ok_or(io::ErrorKind::NotFound.into())
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.files().retain(|name, _| !name.starts_with(path));
        Ok(())
    }

    fn list(&self, path: &Path) -> io::Result<Vec<String>> {
        Ok(self
            .files()
            .keys()
            .filter(|name| name.parent() == Some(path))
            .filter_map(|name| name.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect())
    }

    fn sync_dir(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    fn lock(&self, _path: &Path) -> io::Result<Box<dyn Any + Send + Sync>> {
        Ok(Box::new(()))
    }
}

#[cfg(test)]
pub use sim::Sim;

#[cfg(test)]
mod sim {
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;

    /// A disk in memory, which fails the operation a test chooses and crashes as a
    /// test asks; see the glossary.
    pub struct Sim {
        state: Mutex<State>,
    }

    #[derive(Clone, Default)]
    struct State {
        /// The bytes of each file, by its number, and what of them is synced.
        files: HashMap<u64, (Vec<u8>, Vec<u8>)>,
        /// The file each path names, and the names that are synced.
        names: BTreeMap<PathBuf, u64>,
        synced: BTreeMap<PathBuf, u64>,
        directories: BTreeSet<PathBuf>,
        next: u64,
        /// The operations that can fail, counted.
        operations: u64,
        /// The operations that fail, counted as `operations` is.
        failing: Option<std::ops::Range<u64>>,
    }

    fn failure() -> io::Error {
        io::Error::other("a failure the test chose")
    }

    impl State {
        /// Counts an operation that can fail, and gives whether it does.
        fn fails(&mut self) -> bool {
            self.operations += 1;
            self.failing
                .as_ref()
                .is_some_and(|failing| failing.contains(&self.operations))
        }
    }

    impl Sim {
        pub fn new() -> Arc<Sim> {
            Arc::new(Sim {
                state: Mutex::new(State::default()),
            })
        }

        fn state(&self) -> std::sync::MutexGuard<'_, State> {
            self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        /// Fails the operation that is `after` operations from now, counting from 1.
        pub fn fail_after(&self, after: u64) {
            self.fail(after, 1);
        }

        /// Fails `count` operations, from the one that is `after` operations from now.
        pub fn fail(&self, after: u64, count: u64) {
            let mut state = self.state();
            let first = state.operations + after;
            state.failing = Some(first..first + count);
        }

        /// Whether a failure chosen has happened.
        pub fn failed(&self) -> bool {
            let state = self.state();
            state
                .failing
                .as_ref()
                .is_some_and(|failing| failing.start <= state.operations)
        }

        pub fn clear_failure(&self) {
            self.state().failing = None;
        }

        /// The disk after a crash; see the glossary. `random` gives a number below the
        /// one it is given, and chooses which unsynced parts are kept.
        pub fn crashed(&self, random: &mut dyn FnMut(u64) -> u64) -> Arc<Sim> {
            let state = self.state();
            let mut names = BTreeMap::new();
            let paths: BTreeSet<&PathBuf> = state.names.keys().chain(state.synced.keys()).collect();
            for path in paths {
                let chosen = match random(2) {
                    0 => state.synced.get(path),
                    _ => state.names.get(path),
                };
                if let Some(file) = chosen {
                    names.insert(path.clone(), *file);
                }
            }
            let mut files = HashMap::new();
            for file in names.values() {
                let (bytes, synced) = &state.files[file];
                let kept = match bytes.starts_with(synced) {
                    true => {
                        bytes[..synced.len() + random(bytes.len() as u64 - synced.len() as u64 + 1) as usize].to_vec()
                    }
                    false if random(2) == 0 => synced.clone(),
                    false => bytes.clone(),
                };
                files.insert(*file, (kept.clone(), kept));
            }
            Arc::new(Sim {
                state: Mutex::new(State {
                    files,
                    synced: names.clone(),
                    names,
                    directories: state.directories.clone(),
                    next: state.next,
                    operations: 0,
                    failing: None,
                }),
            })
        }
    }

    struct SimFile {
        sim: Arc<Sim>,
        file: u64,
    }

    impl Handle for SimFile {
        fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()> {
            let state = self.sim.state();
            let data = &state.files[&self.file].0;
            let end = offset as usize + bytes.len();
            match data.get(offset as usize..end) {
                Some(read) => {
                    bytes.copy_from_slice(read);
                    Ok(())
                }
                None => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            }
        }

        fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<()> {
            let mut state = self.sim.state();
            let fails = state.fails();
            let written = if fails { &bytes[..bytes.len() / 2] } else { bytes };
            let data = &mut state.files.get_mut(&self.file).expect("an open file").0;
            let end = offset as usize + written.len();
            if data.len() < end {
                data.resize(end, 0);
            }
            data[offset as usize..end].copy_from_slice(written);
            if fails {
                return Err(failure());
            }
            Ok(())
        }

        fn size(&self) -> io::Result<u64> {
            Ok(self.sim.state().files[&self.file].0.len() as u64)
        }

        fn set_len(&self, length: u64) -> io::Result<()> {
            let mut state = self.sim.state();
            if state.fails() {
                return Err(failure());
            }
            state
                .files
                .get_mut(&self.file)
                .expect("an open file")
                .0
                .resize(length as usize, 0);
            Ok(())
        }

        fn allocate(&self, length: u64) -> io::Result<()> {
            let mut state = self.sim.state();
            if state.fails() {
                return Err(failure());
            }
            let data = &mut state.files.get_mut(&self.file).expect("an open file").0;
            if (data.len() as u64) < length {
                data.resize(length as usize, 0);
            }
            Ok(())
        }

        fn sync(&self, _size: bool) -> io::Result<()> {
            let mut state = self.sim.state();
            if state.fails() {
                return Err(failure());
            }
            let (data, synced) = state.files.get_mut(&self.file).expect("an open file");
            *synced = data.clone();
            Ok(())
        }
    }

    /// `Sim` is used through an `Arc`, which its files hold.
    impl Disk for Arc<Sim> {
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            let mut state = self.state();
            for directory in path.ancestors() {
                state.directories.insert(directory.to_path_buf());
            }
            Ok(())
        }

        fn open(&self, path: &Path) -> io::Result<Arc<dyn Handle>> {
            let mut state = self.state();
            let file = match state.names.get(path) {
                Some(file) => *file,
                None => {
                    if !path.parent().is_some_and(|parent| state.directories.contains(parent)) {
                        return Err(io::Error::from(io::ErrorKind::NotFound));
                    }
                    if state.fails() {
                        return Err(failure());
                    }
                    state.next += 1;
                    let file = state.next;
                    state.files.insert(file, Default::default());
                    state.names.insert(path.to_path_buf(), file);
                    file
                }
            };
            Ok(Arc::new(SimFile {
                sim: self.clone(),
                file,
            }))
        }

        fn exists(&self, path: &Path) -> bool {
            self.state().names.contains_key(path)
        }

        fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
            let state = self.state();
            let file = state.names.get(path).ok_or(io::ErrorKind::NotFound)?;
            Ok(state.files[file].0.clone())
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            let mut state = self.state();
            if state.fails() {
                return Err(failure());
            }
            let file = state.names.remove(from).ok_or(io::ErrorKind::NotFound)?;
            state.names.insert(to.to_path_buf(), file);
            Ok(())
        }

        fn remove(&self, path: &Path) -> io::Result<()> {
            let mut state = self.state();
            if state.fails() {
                return Err(failure());
            }
            state.names.remove(path).ok_or(io::ErrorKind::NotFound)?;
            Ok(())
        }

        fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
            let mut state = self.state();
            state.names.retain(|name, _| !name.starts_with(path));
            state.directories.retain(|name| !name.starts_with(path));
            Ok(())
        }

        fn list(&self, path: &Path) -> io::Result<Vec<String>> {
            let state = self.state();
            if !state.directories.contains(path) {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            Ok(state
                .names
                .keys()
                .filter(|name| name.parent() == Some(path))
                .filter_map(|name| name.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .collect())
        }

        fn sync_dir(&self, path: &Path) -> io::Result<()> {
            let mut state = self.state();
            if state.fails() {
                return Err(failure());
            }
            let within = |name: &PathBuf| name.parent() == Some(path);
            let State { names, synced, .. } = &mut *state;
            synced.retain(|name, _| !within(name));
            synced.extend(
                names
                    .iter()
                    .filter(|(name, _)| within(name))
                    .map(|(name, file)| (name.clone(), *file)),
            );
            Ok(())
        }

        fn lock(&self, _path: &Path) -> io::Result<Box<dyn Any + Send + Sync>> {
            Ok(Box::new(()))
        }

        fn threaded(&self) -> bool {
            false
        }
    }
}

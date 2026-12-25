use std::cell::{Cell, RefCell};
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use anyhow::{anyhow, bail, Context, Result};
use serde::de::IgnoredAny;

use crate::blocks::Blocks;
use crate::listen::Address;
use crate::record::{Layout, Record};
use crate::stage::{Compiled, Stage, Written};
use crate::value::Value;

#[derive(Clone, Debug)]
pub enum Input {
    Stdin,
    File(PathBuf),
    /// A socket that rows arrive on; see `listen`.
    Listen(Address),
    /// Bytes held in memory under a name, such as the body of an HTTP request.
    Bytes(String, Arc<[u8]>),
}

impl Input {
    /// The input that a name on the command line or in `source()` stands for: `-` for
    /// standard input, an address to listen on, or else a file.
    pub fn named(name: &str) -> Input {
        match (name, Address::named(name)) {
            ("-", _) => Input::Stdin,
            (_, Some(address)) => Input::Listen(address),
            _ => Input::File(PathBuf::from(name)),
        }
    }

    /// NOTE: a listening input is opened by `Source::open()`, which knows its options.
    pub fn open(&self) -> Result<Box<dyn Read>> {
        self.opened(false)
    }

    /// `open()`, for an input whose first line is a header row if `header`, which a file
    /// that a live stream reads from its end keeps; see `crate::live::Follow`.
    pub fn opened(&self, header: bool) -> Result<Box<dyn Read>> {
        let reader: Box<dyn Read> = match self {
            Input::Listen(address) => bail!("{address} is not read here"),
            Input::Stdin => match REFUSED.get() {
                Some(why) => bail!("{why}"),
                None if crate::live::following() => Box::new(crate::live::Arriving::stdin()),
                None => Box::new(io::stdin().lock()),
            },
            Input::File(path) if crate::live::following() => {
                Box::new(crate::live::Follow::open(path, header).with_context(|| format!("cannot open {self}"))?)
            }
            Input::File(path) => Box::new(File::open(path).with_context(|| format!("cannot open {self}"))?),
            Input::Bytes(_, bytes) => Box::new(io::Cursor::new(bytes.clone())),
        };
        let reader = decompressed(reader).with_context(|| format!("cannot read {self}"))?;
        Ok(Box::new(Lossy::new(reader, self.to_string())))
    }

    /// The name a program sees for the input: the path, or `-` for standard input.
    pub fn name(&self) -> String {
        match self {
            Input::Stdin => "-".to_string(),
            Input::File(path) => path.display().to_string(),
            Input::Listen(address) => address.to_string(),
            Input::Bytes(name, _) => name.clone(),
        }
    }

    /// Whether standard input starts with a JSON object or array. One that is cut off
    /// by the end of what has arrived so far counts, so a log line such as
    /// `[12:00] started` does not and `[1, 2]` does. Nothing is consumed, so the input
    /// can still be read from its start. NOTE: this waits for the first input to arrive.
    pub fn stdin_looks_like_json() -> bool {
        if REFUSED.get().is_some() {
            return false;
        }
        let mut stdin = io::stdin().lock();
        let Ok(buffer) = stdin.fill_buf() else {
            return false;
        };
        let first = buffer.iter().find(|byte| !byte.is_ascii_whitespace());
        if !matches!(first, Some(b'{' | b'[')) {
            return false;
        }
        match serde_json::Deserializer::from_slice(buffer)
            .into_iter::<IgnoredAny>()
            .next()
        {
            Some(Err(error)) => error.is_eof(),
            _ => true,
        }
    }
}

/// Why standard input is not read, if it is not.
static REFUSED: OnceLock<String> = OnceLock::new();

/// Has every later read of standard input fail with `why`.
pub fn refuse_stdin(why: String) {
    let _ = REFUSED.set(why);
}

impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Input::Stdin => write!(f, "standard input"),
            Input::File(path) => write!(f, "{}", path.display()),
            Input::Listen(address) => write!(f, "{address}"),
            Input::Bytes(name, _) => write!(f, "{name}"),
        }
    }
}

/// The files hawk may use; see `confine()`.
struct Confined {
    root: PathBuf,
    write: bool,
    hidden: bool,
}

static CONFINED: OnceLock<Confined> = OnceLock::new();

/// Confines the files that hawk reads and writes to `root` and the folders below it for
/// the rest of the process. Every write is refused unless `write`, and every path below
/// `root` through a name that starts with `.` unless `hidden`, e.g. `.env` or
/// `.ssh/id_ed25519`. Standard input and sockets are refused too. `hawk mcp` calls this,
/// so that an AI assistant reaches only the files it was given.
///
/// NOTE: inputs are checked by `admit()`, which `script::stream::Stream::read()` calls,
/// and outputs by `Output::create()`. A new way to open a file has to call one of them.
pub fn confine(root: &Path, write: bool, hidden: bool) -> Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("cannot find {}", root.display()))?;
    CONFINED
        .set(Confined { root, write, hidden })
        .map_err(|_| anyhow!("files are already confined"))
}

/// The folder that files are confined to, if `confine()` was called.
pub fn confined() -> Option<&'static Path> {
    CONFINED.get().map(|confined| confined.root.as_path())
}

/// Fails if `input` may not be read, as `confine()` decides.
pub fn admit(input: &Input) -> Result<()> {
    match input {
        _ if CONFINED.get().is_none() => Ok(()),
        Input::File(path) => within(path, false),
        Input::Bytes(..) => Ok(()),
        other => bail!("only files are read here, not {other}"),
    }
}

/// Fails if `path` may not be read, or written if `writing`, as `confine()` decides. A
/// path is resolved through its links first, so a link cannot lead out of the root or
/// to a hidden file.
fn within(path: &Path, writing: bool) -> Result<()> {
    let Some(Confined { root, write, hidden }) = CONFINED.get() else {
        return Ok(());
    };
    if writing && !write {
        bail!(
            "{} cannot be written, as hawk mcp was started without --write",
            path.display()
        );
    }
    let resolved = match (path.canonicalize(), writing) {
        (Ok(resolved), _) => resolved,
        (Err(_), true) => {
            let folder = path.parent().filter(|folder| !folder.as_os_str().is_empty());
            let folder = folder.unwrap_or(Path::new(".")).canonicalize();
            let folder = folder.with_context(|| format!("cannot find the folder of {}", path.display()))?;
            folder.join(path.file_name().unwrap_or_default())
        }
        (Err(_), false) if !lexical(path).starts_with(root) => outside(path, root)?,
        (Err(error), false) => bail!("cannot open {}: {error}", path.display()),
    };
    let Ok(below) = resolved.strip_prefix(root) else {
        return outside(path, root);
    };
    if !hidden && below.iter().any(|name| name.to_string_lossy().starts_with('.')) {
        bail!("{} is hidden, as hawk mcp was started without --hidden", path.display());
    }
    Ok(())
}

fn outside<T>(path: &Path, root: &Path) -> Result<T> {
    bail!(
        "{} is outside {}, the folder hawk may use",
        path.display(),
        root.display()
    )
}

/// `path` made absolute and rid of `.` and `..` without reading the file system, for a
/// path that does not exist. A missing file outside the root is refused as outside, so
/// that errors do not tell which files exist there.
fn lexical(path: &Path) -> PathBuf {
    let absolute = std::env::current_dir().unwrap_or_default().join(path);
    let mut normal = PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    normal
}

#[derive(Clone, Debug)]
pub enum Output {
    Stdout,
    /// A writer that something else reads from, such as the body of an HTTP response.
    Writer(Shared),
    File(PathBuf),
    /// A file that is added to, for an output that `format::Split` closed and came
    /// back to.
    Append(PathBuf),
    /// A file that is also read as an input. Rows are written to `temp`, which
    /// `replace()` renames to `target` once every input has been read.
    Replace {
        target: PathBuf,
        temp: PathBuf,
    },
}

impl Output {
    /// The output to use for `self` in a run that reads `inputs`: a file that is one of
    /// them is written through a temporary file beside it.
    pub fn beside(&self, inputs: &[PathBuf]) -> Output {
        let Output::File(path) = self else {
            return self.clone();
        };
        let Ok(target) = path.canonicalize() else {
            return self.clone();
        };
        if !inputs
            .iter()
            .any(|input| input.canonicalize().is_ok_and(|input| input == target))
        {
            return self.clone();
        }
        Output::replacing(target)
    }

    /// An output that takes the place of the file `target` once the run succeeds, through
    /// a temporary file beside it.
    pub fn replacing(target: PathBuf) -> Output {
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let temp = target.with_file_name(format!(".{name}.hawk-{}", std::process::id()));
        Output::Replace { target, temp }
    }

    /// The path that decides the format of the output, if it is a file.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Output::Stdout | Output::Writer(_) => None,
            Output::File(path) | Output::Append(path) | Output::Replace { target: path, .. } => Some(path),
        }
    }

    /// Finishes an `Output::Replace`: on `success` the temporary file takes the place of
    /// the target, and otherwise it is removed and the target is left as it was.
    ///
    /// NOTE: the temporary file is synced before the rename and the folder after it, so a
    /// crash leaves the old file or the whole new one, never an empty or partial one.
    pub fn replace(&self, success: bool) -> Result<()> {
        let Output::Replace { target, temp } = self else {
            return Ok(());
        };
        if !temp.exists() {
            return Ok(());
        }
        if !success {
            return std::fs::remove_file(temp).with_context(|| format!("cannot remove {}", temp.display()));
        }
        let replaced = || -> io::Result<()> {
            File::open(temp)?.sync_all()?;
            std::fs::rename(temp, target)?;
            let folder = target.parent().filter(|folder| !folder.as_os_str().is_empty());
            File::open(folder.unwrap_or(Path::new(".")))?.sync_all()
        };
        replaced().with_context(|| format!("cannot replace {}", target.display()))
    }

    pub fn create(&self) -> Result<Box<dyn Write>> {
        if let Some(path) = self.path() {
            within(path, true)?;
        }
        Ok(match self {
            Output::Stdout if showing() => Box::new(ShownWriter),
            Output::Stdout => Box::new(io::stdout().lock()),
            Output::Writer(shared) => Box::new(shared.clone()),
            Output::File(path) => {
                Box::new(File::create(path).with_context(|| format!("cannot create {}", path.display()))?)
            }
            Output::Append(path) => Box::new(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .with_context(|| format!("cannot add to {}", path.display()))?,
            ),
            Output::Replace { target, temp } => {
                let file = File::create(temp).with_context(|| format!("cannot create {}", temp.display()))?;
                if let Ok(metadata) = std::fs::metadata(target) {
                    file.set_permissions(metadata.permissions())?;
                }
                Box::new(file)
            }
        })
    }
}

/// A writer that outputs share; see `Output::Writer`.
#[derive(Clone)]
pub struct Shared(pub Arc<Mutex<dyn Write + Send>>);

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Shared")
    }
}

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).flush()
    }
}

/// Adds to `buffer` what one read of `reader` gives, at most `limit` bytes, and gives
/// how many. It waits for no more than that read does, so that the input of a live
/// stream can be idle; see `crate::live::idle()`.
pub fn read_more(reader: &mut impl Read, buffer: &mut Vec<u8>, limit: usize) -> io::Result<usize> {
    let start = buffer.len();
    buffer.resize(start + limit, 0);
    loop {
        match reader.read(&mut buffer[start..]) {
            Ok(count) => {
                buffer.truncate(start + count);
                return Ok(count);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                buffer.truncate(start);
                return Err(error);
            }
        }
    }
}

/// `reader`, decompressed if it starts as gzip or zstd does, and otherwise as it is.
fn decompressed(mut reader: Box<dyn Read>) -> io::Result<Box<dyn Read>> {
    let mut head = Vec::with_capacity(4);
    while head.len() < 4 {
        if reader.by_ref().take(4 - head.len() as u64).read_to_end(&mut head)? == 0 {
            break;
        }
    }
    let whole = io::Cursor::new(head.clone()).chain(reader);
    Ok(match head.as_slice() {
        [0x1f, 0x8b, ..] => Box::new(flate2::read::MultiGzDecoder::new(whole)),
        [0x28, 0xb5, 0x2f, 0xfd] => Box::new(zstd::stream::read::Decoder::new(whole)?),
        _ => Box::new(whole),
    })
}

/// The path of a file without the extension of a compression that `Input::open()`
/// undoes, so `orders.csv.gz` is `orders.csv`.
pub fn uncompressed(path: &Path) -> &Path {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("gz" | "zst") => path.file_stem().map_or(path, Path::new),
        _ => path,
    }
}

/// Passes on what `reader` gives, leaving out every line that starts with `prefix`, for
/// `Source::comment`. With `quotes`, a line break inside a double-quoted field of CSV
/// does not start a line.
pub struct Uncommented<R> {
    reader: R,
    prefix: Vec<u8>,
    quotes: bool,
    /// What was read and not yet looked at.
    held: Vec<u8>,
    /// What is to be passed on, from `start`.
    ready: Vec<u8>,
    start: usize,
    /// Whether the next byte of `held` starts a line.
    line: bool,
    /// Whether the bytes up to the next line break are left out.
    skipping: bool,
    quoted: bool,
    ended: bool,
}

impl<R: Read> Uncommented<R> {
    pub fn new(reader: R, prefix: &str, quotes: bool) -> Self {
        Uncommented {
            reader,
            prefix: prefix.as_bytes().to_vec(),
            quotes,
            held: Vec::new(),
            ready: Vec::new(),
            start: 0,
            line: true,
            skipping: false,
            quoted: false,
            ended: false,
        }
    }

    /// Moves what `held` holds into `ready`, leaving out comment lines. A line start
    /// with fewer bytes after it than `prefix` has is kept in `held` until more arrive.
    fn sift(&mut self) {
        let bytes = std::mem::take(&mut self.held);
        let mut at = 0;
        while at < bytes.len() {
            let rest = &bytes[at..];
            if self.skipping {
                match memchr::memchr(b'\n', rest) {
                    Some(end) => {
                        at += end + 1;
                        (self.skipping, self.line) = (false, true);
                    }
                    None => at = bytes.len(),
                }
                continue;
            }
            if self.line {
                if rest.len() < self.prefix.len() && !self.ended && self.prefix.starts_with(rest) {
                    break;
                }
                self.line = false;
                if rest.starts_with(&self.prefix) {
                    self.skipping = true;
                    continue;
                }
            }
            let end = match self.quotes {
                false => memchr::memchr(b'\n', rest),
                true => {
                    let mut end = None;
                    for found in memchr::memchr2_iter(b'"', b'\n', rest) {
                        match rest[found] {
                            b'"' => self.quoted = !self.quoted,
                            _ if !self.quoted => {
                                end = Some(found);
                                break;
                            }
                            _ => {}
                        }
                    }
                    end
                }
            };
            match end {
                Some(end) => {
                    self.ready.extend_from_slice(&rest[..=end]);
                    at += end + 1;
                    self.line = true;
                }
                None => {
                    self.ready.extend_from_slice(rest);
                    at = bytes.len();
                }
            }
        }
        self.held = bytes[at..].to_vec();
    }
}

impl<R: Read> Read for Uncommented<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.start == self.ready.len() {
            if self.ended && self.held.is_empty() {
                return Ok(0);
            }
            (self.ready, self.start) = (Vec::new(), 0);
            let mut more = vec![0u8; 64 * 1024];
            let count = self.reader.read(&mut more)?;
            self.ended = count == 0;
            self.held.extend_from_slice(&more[..count]);
            self.sift();
        }
        let count = buffer.len().min(self.ready.len() - self.start);
        buffer[..count].copy_from_slice(&self.ready[self.start..self.start + count]);
        self.start += count;
        Ok(count)
    }
}

/// Passes on what `reader` gives, with each run of bytes that is not UTF-8 replaced by
/// U+FFFD, so that every reader of rows is given valid text. The first replacement is
/// reported on standard error.
pub struct Lossy<R> {
    reader: R,
    name: String,
    /// Valid text not yet passed on, from `start`.
    ready: Vec<u8>,
    start: usize,
    /// The bytes of a character that the last read ended in the middle of.
    partial: Vec<u8>,
    /// What was read last, kept to read into again.
    buffer: Vec<u8>,
    warned: bool,
}

impl<R: Read> Lossy<R> {
    pub fn new(reader: R, name: String) -> Self {
        Lossy {
            reader,
            name,
            ready: Vec::new(),
            start: 0,
            partial: Vec::new(),
            buffer: Vec::new(),
            warned: false,
        }
    }

    fn replace(&mut self) {
        self.ready.extend_from_slice("\u{FFFD}".as_bytes());
        if !self.warned {
            eprintln!(
                "hawk: warning: {} is not all UTF-8; what is not is read as \u{FFFD}",
                self.name
            );
            self.warned = true;
        }
    }

    /// Reads more from `reader` into `ready`. Returns false at the end of the input.
    fn fill(&mut self) -> io::Result<bool> {
        let mut bytes = std::mem::take(&mut self.buffer);
        bytes.clear();
        bytes.append(&mut self.partial);
        let held = bytes.len();
        bytes.resize(held + 64 * 1024, 0);
        let count = self.reader.read(&mut bytes[held..])?;
        bytes.truncate(held + count);
        self.start = 0;
        if count == 0 {
            self.ready.clear();
            self.buffer = bytes;
            if held > 0 {
                self.replace();
            }
            return Ok(held > 0);
        }
        // Valid text, as nearly all is, is passed on as it was read.
        if std::str::from_utf8(&bytes).is_ok() {
            self.buffer = std::mem::replace(&mut self.ready, bytes);
            return Ok(true);
        }
        self.ready.clear();
        let mut rest = &bytes[..];
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    self.ready.extend_from_slice(text.as_bytes());
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    self.ready.extend_from_slice(valid);
                    match error.error_len() {
                        Some(length) => {
                            self.replace();
                            rest = &after[length..];
                        }
                        None => {
                            self.partial = after.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        self.buffer = bytes;
        Ok(true)
    }
}

impl<R: Read> Read for Lossy<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.start == self.ready.len() {
            if !self.fill()? {
                return Ok(0);
            }
        }
        let count = buffer.len().min(self.ready.len() - self.start);
        buffer[..count].copy_from_slice(&self.ready[self.start..self.start + count]);
        self.start += count;
        Ok(count)
    }
}

/// What the full-screen REPL shows in place of standard output: text written there, or
/// the rows of a table, which it draws itself.
pub enum Shown {
    Text(String),
    /// The entries `?name` gives from the reference, which the full-screen REPL styles
    /// as its panel does.
    Help(Vec<String>),
    Table {
        /// The names of the columns, or `None` when they have none.
        names: Option<Vec<String>>,
        /// Whether a row's value of a column is its field of the column's name, as
        /// for rows that name their own fields, and not the field at its position.
        by_name: bool,
        rows: Blocks,
    },
}

/// The most bytes of text an entry shows. The rest is dropped, and a line says so.
const SHOWN_TEXT: usize = 16 << 20;

/// Whether the work of some threads is to stop, as Ctrl-C asks in the full-screen REPL.
/// Sinks, the reading loops and a hook in Lua check it, and fail with `CANCELLED`.
///
/// Every thread obeys one that they share, but for those that `obey()` another.
/// NOTE: a thread that does part of another's work has to obey what that one does.
#[derive(Clone, Default)]
pub struct Stopper(Arc<AtomicBool>);

static SHARED: LazyLock<Stopper> = LazyLock::new(Stopper::default);

thread_local! {
    static OBEYED: RefCell<Stopper> = RefCell::new(SHARED.clone());
}

impl Stopper {
    /// The one that this thread obeys.
    pub fn obeyed() -> Stopper {
        OBEYED.with_borrow(Stopper::clone)
    }

    /// Has this thread obey it.
    pub fn obey(self) {
        OBEYED.set(self);
    }

    /// Stops the work, or lets the next begin. Any thread may call it.
    pub fn stop(&self, stop: bool) {
        self.0.store(stop, Ordering::Relaxed);
    }
}

pub const CANCELLED: &str = "cancelled";

/// `Stopper::stop()` for the work of this thread.
pub fn cancel(cancel: bool) {
    OBEYED.with_borrow(|stopper| stopper.stop(cancel));
}

pub fn cancelled() -> bool {
    OBEYED.with_borrow(|stopper| stopper.0.load(Ordering::Relaxed))
}

/// Fails with `CANCELLED` if the entry is to stop, looking only once every
/// `CHECKED` times `count` goes up, for a loop over rows.
pub fn check_at(count: usize) -> Result<()> {
    match count.is_multiple_of(CHECKED) {
        true => check(),
        false => Ok(()),
    }
}

/// How often `check_at()` looks.
const CHECKED: usize = 1 << 14;

/// Fails with `CANCELLED` if the entry is to stop.
pub fn check() -> Result<()> {
    match cancelled() {
        true => bail!(CANCELLED),
        false => Ok(()),
    }
}

/// What gives the full-screen REPL what standard output shows.
pub type Show = Box<dyn Fn(Shown)>;

/// Sends what standard output shows to `show`, or to the terminal again for `None`.
pub fn show_on(show: Option<Show>) {
    SHOWN.set(show);
    SHOWN_BYTES.set(0);
}

/// Whether standard output is shown by the full-screen REPL.
pub fn showing() -> bool {
    SHOWN.with_borrow(Option::is_some)
}

/// Gives `shown` to the full-screen REPL.
pub fn show(shown: Shown) {
    SHOWN.with_borrow(|show| {
        if let Some(show) = show {
            show(shown);
        }
    });
}

/// Writes `text` to standard output, or gives it to the full-screen REPL.
fn write_out(text: &[u8]) -> io::Result<()> {
    if !showing() {
        let mut stdout = io::stdout();
        stdout.write_all(text)?;
        return stdout.flush();
    }
    let before = SHOWN_BYTES.get();
    SHOWN_BYTES.set(before + text.len());
    match before + text.len() <= SHOWN_TEXT {
        true => show(Shown::Text(String::from_utf8_lossy(text).into_owned())),
        false if before <= SHOWN_TEXT => show(Shown::Text("\n(the rest of the output is not shown)\n".to_string())),
        false => {}
    }
    Ok(())
}

/// Standard output in the full-screen REPL.
struct ShownWriter;

impl Write for ShownWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if cancelled() {
            return Err(io::Error::other(CANCELLED));
        }
        write_out(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

thread_local! {
    /// Where standard output goes in the full-screen REPL; see `show_on()`.
    static SHOWN: RefCell<Option<Show>> = const { RefCell::new(None) };
    /// The bytes of text shown for the entry so far.
    static SHOWN_BYTES: Cell<usize> = const { Cell::new(0) };
    /// Whether the last row written to standard output was more than a lone null or
    /// false, if any row was written; see `gave_a_result()`.
    static RESULT: Cell<Option<bool>> = const { Cell::new(None) };
    /// What `print()` was given and no `Echo` has written yet.
    static PRINTED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// How many `Echo` stages exist.
    static ECHOES: Cell<usize> = const { Cell::new(0) };
    /// The status that the program asked to end with; see `exit()`.
    static EXIT: Cell<Option<i32>> = const { Cell::new(None) };
}

/// Writes `text` to standard output in order with the rows written there: after the
/// rows pushed so far, and before those pushed later. With no `Echo` to place it, it is
/// written at once.
pub fn print(text: &[u8]) -> io::Result<()> {
    if ECHOES.get() == 0 {
        return write_out(text);
    }
    PRINTED.with_borrow_mut(|printed| printed.extend_from_slice(text));
    Ok(())
}

/// Records that the program asked to end with `status`. The run then stops reading,
/// finishes its streams, and `exit_status()` gives the status to end with.
pub fn exit(status: i32) {
    EXIT.set(Some(status));
}

pub fn exit_status() -> Option<i32> {
    EXIT.get()
}

/// Writes what a program returned that is not a stream, as `print()` writes, and
/// counts it as the last row for `gave_a_result()`. `empty` says it was a lone false.
pub fn returned(text: &[u8], empty: bool) -> io::Result<()> {
    RESULT.set(Some(!empty));
    print(text)
}

/// Has `gave_a_result()` say that the run did.
pub fn give_a_result() {
    RESULT.set(Some(true));
}

/// Whether the run wrote a row to standard output, and its last one was not a single
/// value that is null or false. `--exit-status` turns this into the exit status.
pub fn gave_a_result() -> bool {
    RESULT.get() == Some(true)
}

/// The sink of standard output, with what `print()` was given written between its
/// rows, in the order the program produced them.
pub struct Echo {
    sink: Box<dyn Stage>,
}

impl Echo {
    pub fn new(sink: Box<dyn Stage>) -> Self {
        ECHOES.set(ECHOES.get() + 1);
        Echo { sink }
    }

    /// Writes what has been printed since the last row, after the rows before it.
    fn printed(&mut self) -> Result<()> {
        let text = PRINTED.take();
        if !text.is_empty() {
            self.sink.flush()?;
            write_out(&text)?;
        }
        Ok(())
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        ECHOES.set(ECHOES.get() - 1);
        // What was printed after the last row, e.g. by a failed run, is still written.
        let _ = self.printed();
    }
}

impl Stage for Echo {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.sink.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        check()?;
        self.printed()?;
        let empty = record.len() == 1 && matches!(record.get(0).infer(), Value::Null | Value::Bool(false));
        RESULT.set(Some(!empty));
        self.sink.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.printed()?;
        self.sink.finish()
    }

    fn flush(&mut self) -> Result<()> {
        self.sink.flush()
    }

    fn compiled(&self) -> Option<Compiled> {
        self.sink.compiled()
    }

    fn write(&mut self, written: Written) -> Result<()> {
        check()?;
        self.printed()?;
        if let Some(empty) = written.empty.last() {
            RESULT.set(Some(!empty));
        }
        self.sink.write(written)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::Uncommented;

    /// A reader that gives one byte at a time, so that a prefix arrives over several reads.
    struct Trickle(&'static [u8]);

    impl Read for Trickle {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let Some((first, rest)) = self.0.split_first() else {
                return Ok(0);
            };
            buffer[0] = *first;
            self.0 = rest;
            Ok(1)
        }
    }

    #[test]
    fn a_prefix_over_several_reads_is_a_comment() {
        let text = b"//a\n/b\n\"//\n//c\"\n//d\n/";
        let mut sifted = String::new();
        Uncommented::new(Trickle(text), "//", true)
            .read_to_string(&mut sifted)
            .unwrap();
        assert_eq!(sifted, "/b\n\"//\n//c\"\n/");
    }
}

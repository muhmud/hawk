use std::cell::{Cell, RefCell};
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::de::IgnoredAny;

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
        let reader: Box<dyn Read> = match self {
            Input::Listen(address) => bail!("{address} is not read here"),
            Input::Stdin => Box::new(io::stdin().lock()),
            Input::File(path) => Box::new(File::open(path).with_context(|| format!("cannot open {self}"))?),
        };
        Ok(Box::new(Lossy::new(reader, self.to_string())))
    }

    /// The name a program sees for the input: the path, or `-` for standard input.
    pub fn name(&self) -> String {
        match self {
            Input::Stdin => "-".to_string(),
            Input::File(path) => path.display().to_string(),
            Input::Listen(address) => address.to_string(),
        }
    }

    /// Whether standard input starts with a JSON object or array. One that is cut off
    /// by the end of what has arrived so far counts, so a log line such as
    /// `[12:00] started` does not and `[1, 2]` does. Nothing is consumed, so the input
    /// can still be read from its start. NOTE: this waits for the first input to arrive.
    pub fn stdin_looks_like_json() -> bool {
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

impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Input::Stdin => write!(f, "standard input"),
            Input::File(path) => write!(f, "{}", path.display()),
            Input::Listen(address) => write!(f, "{address}"),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Output {
    Stdout,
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
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let temp = target.with_file_name(format!(".{name}.hawk-{}", std::process::id()));
        Output::Replace { target, temp }
    }

    /// The path that decides the format of the output, if it is a file.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Output::Stdout => None,
            Output::File(path) | Output::Append(path) | Output::Replace { target: path, .. } => Some(path),
        }
    }

    /// Finishes an `Output::Replace`: on `success` the temporary file takes the place of
    /// the target, and otherwise it is removed and the target is left as it was.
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
        std::fs::rename(temp, target).with_context(|| format!("cannot replace {}", target.display()))
    }

    pub fn create(&self) -> Result<Box<dyn Write>> {
        Ok(match self {
            Output::Stdout => Box::new(io::stdout().lock()),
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

thread_local! {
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
        let mut stdout = io::stdout();
        stdout.write_all(text)?;
        return stdout.flush();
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
            let mut stdout = io::stdout();
            stdout.write_all(&text)?;
            stdout.flush()?;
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

    fn write(&mut self, written: &Written) -> Result<()> {
        self.printed()?;
        if let Some(empty) = written.empty.last() {
            RESULT.set(Some(!empty));
        }
        self.sink.write(written)
    }
}

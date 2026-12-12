use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::de::IgnoredAny;

use crate::listen::Address;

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
        Ok(match self {
            Input::Listen(address) => bail!("{address} is not read here"),
            Input::Stdin => Box::new(io::stdin().lock()),
            Input::File(path) => Box::new(File::open(path).with_context(|| format!("cannot open {self}"))?),
        })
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
            Output::File(path) | Output::Replace { target: path, .. } => Some(path),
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

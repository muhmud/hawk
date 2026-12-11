use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};

#[derive(Clone, Debug)]
pub enum Input {
    Stdin,
    File(PathBuf),
}

impl Input {
    pub fn open(&self) -> Result<Box<dyn Read>> {
        Ok(match self {
            Input::Stdin => Box::new(io::stdin().lock()),
            Input::File(path) => Box::new(File::open(path).with_context(|| format!("cannot open {self}"))?),
        })
    }

    /// Whether standard input starts with `{` or `[`. Nothing is consumed, so the input
    /// can still be read from its start. NOTE: this waits for the first input to arrive.
    pub fn stdin_looks_like_json() -> bool {
        let mut stdin = io::stdin().lock();
        let first = stdin
            .fill_buf()
            .ok()
            .and_then(|buffer| buffer.iter().find(|byte| !byte.is_ascii_whitespace()).copied());
        matches!(first, Some(b'{' | b'['))
    }
}

impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Input::Stdin => write!(f, "standard input"),
            Input::File(path) => write!(f, "{}", path.display()),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Output {
    Stdout,
    File(PathBuf),
}

impl Output {
    pub fn create(&self) -> Result<Box<dyn Write>> {
        Ok(match self {
            Output::Stdout => Box::new(io::stdout().lock()),
            Output::File(path) => {
                Box::new(File::create(path).with_context(|| format!("cannot create {}", path.display()))?)
            }
        })
    }
}

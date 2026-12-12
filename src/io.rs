use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::de::IgnoredAny;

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

    /// The name a program sees for the input: the path, or `-` for standard input.
    pub fn name(&self) -> String {
        match self {
            Input::Stdin => "-".to_string(),
            Input::File(path) => path.display().to_string(),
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

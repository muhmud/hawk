//! The entries of earlier runs of the REPL, for Up and Down, ghost text and Ctrl-R.
//!
//! They are kept in `.hawk_history.jsonl` in the home directory, one JSON object a
//! line, e.g. `{"entry":"orders:head(3)","dir":"/home/ann/sales"}`, so that an entry of
//! several lines stays one entry.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

/// The most entries kept in memory and searched.
const KEPT: usize = 10_000;

#[derive(Default)]
pub struct History {
    entries: Vec<String>,
    file: Option<PathBuf>,
    browsing: Option<Browsing>,
}

/// Where Up and Down have got to, and what was typed before the first Up.
struct Browsing {
    at: usize,
    draft: String,
}

impl History {
    /// The entries saved by earlier runs. Without any, the lines of `.hawk_history`,
    /// which the line-at-a-time REPL keeps, are taken as entries.
    pub fn load() -> History {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let file = home.as_ref().map(|home| home.join(".hawk_history.jsonl"));
        let mut entries: Vec<String> = match file.as_ref().and_then(|file| std::fs::read_to_string(file).ok()) {
            Some(text) => text
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter_map(|saved| saved.get("entry")?.as_str().map(str::to_string))
                .collect(),
            None => home
                .and_then(|home| std::fs::read_to_string(home.join(".hawk_history")).ok())
                .map(|text| {
                    text.lines()
                        .filter(|line| *line != "#V2" && !line.trim().is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        };
        if entries.len() > KEPT {
            entries.drain(..entries.len() - KEPT);
        }
        History {
            entries,
            file,
            browsing: None,
        }
    }

    /// The entries, oldest first.
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Adds `entry`, unless it is the last one, and saves it.
    pub fn add(&mut self, entry: &str) {
        self.browsing = None;
        if self.entries.last().is_some_and(|last| last == entry) {
            return;
        }
        self.entries.push(entry.to_string());
        let Some(file) = &self.file else {
            return;
        };
        let saved = serde_json::json!({
            "entry": entry,
            "dir": std::env::current_dir().ok().map(|dir| dir.display().to_string()),
        });
        if let Ok(mut out) = OpenOptions::new().create(true).append(true).open(file) {
            let _ = writeln!(out, "{saved}");
        }
    }

    /// The rest of the newest entry that starts with `typed`, for ghost text.
    pub fn suggest(&self, typed: &str) -> Option<&str> {
        if typed.trim().is_empty() {
            return None;
        }
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.len() > typed.len() && entry.starts_with(typed))
            .map(|entry| &entry[typed.len()..])
    }

    /// The entry before the one shown, among those that start with what was typed
    /// before the first Up. `current` is what the input holds now.
    pub fn older(&mut self, current: &str) -> Option<String> {
        let browsing = self.browsing.get_or_insert_with(|| Browsing {
            at: self.entries.len(),
            draft: current.to_string(),
        });
        let found = self.entries[..browsing.at]
            .iter()
            .rposition(|entry| entry.starts_with(&browsing.draft) && entry != current)?;
        browsing.at = found;
        Some(self.entries[found].clone())
    }

    /// The entry after the one shown, or what was typed before the first Up once past
    /// the newest.
    pub fn newer(&mut self, current: &str) -> Option<String> {
        let browsing = self.browsing.as_mut()?;
        let found = self.entries[browsing.at + 1..]
            .iter()
            .position(|entry| entry.starts_with(&browsing.draft) && entry != current)
            .map(|found| browsing.at + 1 + found);
        match found {
            Some(found) => {
                browsing.at = found;
                Some(self.entries[found].clone())
            }
            None => {
                let draft = std::mem::take(&mut browsing.draft);
                self.browsing = None;
                Some(draft)
            }
        }
    }

    /// Ends browsing, as typing does.
    pub fn stop(&mut self) {
        self.browsing = None;
    }

    /// The entries that hold every word of `query`, ignoring case, newest first, each
    /// once.
    pub fn search(&self, query: &str) -> Vec<String> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut found: Vec<String> = Vec::new();
        for entry in self.entries.iter().rev() {
            let lower = entry.to_lowercase();
            if words.iter().all(|word| lower.contains(word)) && !found.contains(entry) {
                found.push(entry.clone());
                if found.len() == 200 {
                    break;
                }
            }
        }
        found
    }
}

//! hawk's settings, from `hawk/config.toml` in `$XDG_CONFIG_HOME`, or in `~/.config`
//! when that is not set:
//!
//! ```toml
//! [repl]
//! panel = false   # start the REPL with the help panel hidden
//! mouse = false   # the mouse selects text, as `.mouse` turns off
//! vi = true       # vi keys, as `.vi` turns on
//! ```
//!
//! setting   a key of a table of the file, named with its table, e.g. `repl.panel`
//! problem   what is wrong with a setting or the file, which is told and passed over,
//!           e.g. `repl.panle is not a setting`

use std::path::PathBuf;

/// The settings, each as the file gives it or else its default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Whether the full-screen REPL starts with its panel shown.
    pub panel: bool,
    /// Whether the full-screen REPL starts with the mouse wheel scrolling the transcript.
    pub mouse: bool,
    /// Whether the REPL starts with vi keys, if the file says.
    pub vi: Option<bool>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            panel: true,
            mouse: true,
            vi: None,
        }
    }
}

/// Where the settings are read from, if there is a home directory or
/// `$XDG_CONFIG_HOME`.
pub fn path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|base| !base.is_empty()) {
        Some(base) => PathBuf::from(base),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("hawk").join("config.toml"))
}

/// The settings of the file at `path()`, and its problems, each starting with the
/// file's path. No file gives the defaults.
pub fn load() -> (Config, Vec<String>) {
    let Some(path) = path() else {
        return (Config::default(), Vec::new());
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (Config::default(), Vec::new());
    };
    let (config, problems) = read(&text);
    let problems = problems
        .into_iter()
        .map(|problem| format!("{}: {problem}", path.display()))
        .collect();
    (config, problems)
}

/// The settings `text` gives, and its problems.
pub fn read(text: &str) -> (Config, Vec<String>) {
    let mut config = Config::default();
    let mut problems = Vec::new();
    let table = match text.parse::<::toml::Table>() {
        Ok(table) => table,
        Err(error) => return (config, vec![error.message().to_string()]),
    };
    for (name, value) in table {
        let ::toml::Value::Table(settings) = value else {
            problems.push(format!("{name} is not a table of settings; there is [repl]"));
            continue;
        };
        if name != "repl" {
            problems.push(format!("[{name}] is not a table of settings; there is [repl]"));
            continue;
        }
        for (key, value) in settings {
            if !["panel", "mouse", "vi"].contains(&key.as_str()) {
                problems.push(format!("repl.{key} is not a setting; there are panel, mouse and vi"));
                continue;
            }
            let ::toml::Value::Boolean(on) = value else {
                problems.push(format!("repl.{key} is true or false"));
                continue;
            };
            match key.as_str() {
                "panel" => config.panel = on,
                "mouse" => config.mouse = on,
                _ => config.vi = Some(on),
            }
        }
    }
    (config, problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_read_and_problems_told() {
        assert_eq!(read(""), (Config::default(), Vec::new()));
        let (config, problems) = read("[repl]\npanel = false\nvi = true\n");
        assert_eq!(
            config,
            Config {
                panel: false,
                mouse: true,
                vi: Some(true)
            }
        );
        assert!(problems.is_empty());
        let (config, problems) = read("[repl]\npanle = false\nmouse = 1\n[colours]\nx = 1\n");
        assert_eq!(config, Config::default());
        assert_eq!(
            problems,
            [
                "repl.panle is not a setting; there are panel, mouse and vi",
                "repl.mouse is true or false",
                "[colours] is not a table of settings; there is [repl]",
            ]
        );
        assert_eq!(read("[repl").1.len(), 1);
    }
}

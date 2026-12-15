//! What Tab offers in the full-screen REPL, worked out on the program's thread, which
//! holds the names an entry can use.
//!
//! word      the text before the cursor that a choice takes the place of, e.g. `cus`
//!           in `orders:select { 'cus`
//! context   what the cursor is in, which decides the choices:
//!             `.for`                        a command
//!             `source('data/or`             a path
//!             `orders:where 'qty > 5 and c` a column of `orders`
//!             `orders:sel`                  a method of a stream
//!             `ord`                         a name, a function or a keyword
//!
//! NOTE: it looks only at the text before the cursor, and runs nothing. A stream's
//! columns come from `Stream::columns_known()`, so for a `select` they are a guess.

use mlua::{AnyUserData, Function, Lua, Table, Value};

use super::super::stream::Stream;

/// The choices for the word before the cursor.
pub struct Choices {
    pub word: String,
    pub choices: Vec<String>,
}

const COMMANDS: [&str; 6] = [".format", ".help", ".mouse", ".vi", ".quit", ".exit"];

const FORMATS: [&str; 12] = [
    "csv",
    "tsv",
    "json",
    "yaml",
    "toml",
    "xml",
    "logfmt",
    "env",
    "properties",
    "text",
    "parquet",
    "table",
];

const KEYWORDS: [&str; 22] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local", "nil",
    "not", "or", "repeat", "return", "then", "true", "until", "while",
];

fn wordy(letter: char) -> bool {
    letter.is_alphanumeric() || letter == '_'
}

/// The identifier that `text` ends with.
fn last_word(text: &str) -> &str {
    let start = text
        .char_indices()
        .rev()
        .take_while(|(_, letter)| wordy(*letter))
        .last()
        .map_or(text.len(), |(at, _)| at);
    &text[start..]
}

/// The choices for `before`, the text of the entry before the cursor.
pub fn choices(lua: &Lua, env: &Table, before: &str) -> Choices {
    let line = before.rsplit('\n').next().unwrap_or(before);
    if before.trim_start().starts_with('.') && !before.contains('\n') {
        return command(line.trim_start());
    }
    let (word, choices) = match open_string(before) {
        Some(quote) => {
            let code = &before[..quote];
            let inside = &before[quote + 1..];
            if code.trim_end().ends_with("source(") || code.trim_end().ends_with("source") {
                paths(inside)
            } else {
                let word = last_word(inside);
                (word.to_string(), columns(env, code).unwrap_or_default())
            }
        }
        None => {
            let word = last_word(before);
            let ahead = before[..before.len() - word.len()].trim_end();
            match ahead.chars().last() {
                Some(':') => (word.to_string(), methods(env)),
                Some('.') => (word.to_string(), fields(env, ahead[..ahead.len() - 1].trim_end())),
                _ if word.is_empty() => (String::new(), Vec::new()),
                _ => (word.to_string(), names(lua, env)),
            }
        }
    };
    let mut choices: Vec<String> = choices
        .into_iter()
        .filter(|choice| choice.starts_with(&word) && *choice != word)
        .collect();
    choices.sort();
    choices.dedup();
    Choices { word, choices }
}

fn command(line: &str) -> Choices {
    match line.split_once(' ') {
        Some((".format", name)) => Choices {
            word: name.to_string(),
            choices: FORMATS
                .iter()
                .filter(|format| format.starts_with(name.trim()))
                .map(|format| format.to_string())
                .collect(),
        },
        Some(_) => Choices {
            word: String::new(),
            choices: Vec::new(),
        },
        None => Choices {
            word: line.to_string(),
            choices: COMMANDS
                .iter()
                .filter(|command| command.starts_with(line) && **command != line)
                .map(|command| command.to_string())
                .collect(),
        },
    }
}

/// The place of the quote that opens a string the end of `text` is in, if it is in
/// one. Long strings and comments are not followed.
fn open_string(text: &str) -> Option<usize> {
    let mut open: Option<(usize, char)> = None;
    let mut escaped = false;
    for (at, letter) in text.char_indices() {
        match open {
            Some(_) if escaped => escaped = false,
            Some(_) if letter == '\\' => escaped = true,
            Some((_, quote)) if letter == quote => open = None,
            Some(_) => {}
            None if letter == '\'' || letter == '"' => open = Some((at, letter)),
            None => {}
        }
    }
    open.map(|(at, _)| at)
}

/// The files and directories that complete `typed`, a path being typed. The word is
/// its last part, after any `/`.
fn paths(typed: &str) -> (String, Vec<String>) {
    let (directory, partial) = match typed.rfind('/') {
        Some(at) => (&typed[..=at], &typed[at + 1..]),
        None => ("", typed),
    };
    let listed = match directory {
        "" => std::fs::read_dir("."),
        directory => std::fs::read_dir(directory),
    };
    let choices = listed
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    if name.starts_with('.') && !partial.starts_with('.') {
                        return None;
                    }
                    let directory = entry.file_type().ok()?.is_dir();
                    Some(if directory { format!("{name}/") } else { name })
                })
                .collect()
        })
        .unwrap_or_default();
    (partial.to_string(), choices)
}

/// The columns of the stream that a string opened after `code` is given to: the
/// stream named at the start of the call chain the string is in, as `orders` in
/// `orders:where(…):select { '`, or the files the REPL was started with, as for
/// `where '`.
fn columns(env: &Table, code: &str) -> Option<Vec<String>> {
    let root = chain_root(code);
    let stream = match env.get::<Value>(root.as_str()).ok()? {
        Value::UserData(data) if data.is::<Stream>() => data,
        _ if root == "source" => return source_columns(env, code),
        _ => match env.get::<Value>("input").ok()? {
            Value::UserData(data) if data.is::<Stream>() => data,
            _ => return None,
        },
    };
    known(&stream)
}

fn known(stream: &AnyUserData) -> Option<Vec<String>> {
    stream.borrow::<Stream>().ok()?.columns_known()
}

/// The columns of `source('path')` at the start of the chain `code` ends in.
fn source_columns(env: &Table, code: &str) -> Option<Vec<String>> {
    let at = code.rfind("source")?;
    let rest = code[at + "source".len()..]
        .trim_start()
        .trim_start_matches('(')
        .trim_start();
    let quote = rest.chars().next().filter(|letter| *letter == '\'' || *letter == '"')?;
    let path = rest[1..].split(quote).next()?;
    let source: Function = env.get("source").ok()?;
    let stream: AnyUserData = source.call(path).ok()?;
    known(&stream)
}

/// The name at the start of the call chain that `code` ends in, e.g. `orders` in
/// `x = orders:where(|qty > 1|):select {`. Brackets are skipped as wholes.
fn chain_root(code: &str) -> String {
    let letters: Vec<char> = code.chars().collect();
    let mut at = letters.len();
    let mut root = String::new();
    loop {
        while at > 0 && letters[at - 1].is_whitespace() {
            at -= 1;
        }
        if at == 0 {
            break;
        }
        match letters[at - 1] {
            '(' | '{' if root.is_empty() => at -= 1,
            ')' | '}' | ']' => {
                let (close, open) = match letters[at - 1] {
                    ')' => (')', '('),
                    '}' => ('}', '{'),
                    _ => (']', '['),
                };
                let mut depth = 0;
                while at > 0 {
                    at -= 1;
                    if letters[at] == close {
                        depth += 1;
                    } else if letters[at] == open {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
            }
            letter if wordy(letter) => {
                let end = at;
                while at > 0 && wordy(letters[at - 1]) {
                    at -= 1;
                }
                root = letters[at..end].iter().collect();
                let mut before = at;
                while before > 0 && letters[before - 1].is_whitespace() {
                    before -= 1;
                }
                match before.checked_sub(1).map(|place| letters[place]) {
                    Some(':' | '.') => at = before - 1,
                    _ => break,
                }
            }
            _ => break,
        }
    }
    root
}

/// The methods of a stream.
fn methods(env: &Table) -> Vec<String> {
    let mut found = Vec::new();
    if let Ok(Value::UserData(stream)) = env.get::<Value>("input") {
        if let Ok(meta) = stream.metatable() {
            if let Ok(Value::Table(index)) = meta.get::<Value>("__index") {
                found.extend(index.pairs::<String, Value>().flatten().map(|(name, _)| name));
            }
        }
    }
    if found.is_empty() {
        // Every stream function of the program is a method too.
        found.extend(
            env.pairs::<String, Value>()
                .flatten()
                .filter(|(_, value)| matches!(value, Value::Function(_)))
                .map(|(name, _)| name),
        );
    }
    found.retain(|name| !name.starts_with("__"));
    found
}

/// The names of hawk's functions and methods: the functions the program defines at
/// the start, and a stream's methods.
pub fn hawk_names(env: &Table) -> Vec<String> {
    let mut names = methods(env);
    names.extend(
        env.pairs::<String, Value>()
            .flatten()
            .filter(|(_, value)| matches!(value, Value::Function(_)))
            .map(|(name, _)| name),
    );
    names.sort();
    names.dedup();
    names
}

/// The fields of the table named `name`, as `math` for `math.fl`.
fn fields(env: &Table, name: &str) -> Vec<String> {
    let name = last_word(name);
    match env.get::<Value>(name) {
        Ok(Value::Table(table)) => table.pairs::<String, Value>().flatten().map(|(key, _)| key).collect(),
        _ => Vec::new(),
    }
}

/// The names an entry can use: its own, hawk's functions, Lua's, and keywords.
fn names(lua: &Lua, env: &Table) -> Vec<String> {
    let mut found: Vec<String> = env.pairs::<String, Value>().flatten().map(|(name, _)| name).collect();
    found.extend(lua.globals().pairs::<String, Value>().flatten().map(|(name, _)| name));
    found.extend(KEYWORDS.iter().map(|keyword| keyword.to_string()));
    found.retain(|name| !name.starts_with('_'));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_of_a_chain_is_found() {
        assert_eq!(chain_root("orders:where(|qty > 1|):select { "), "orders");
        assert_eq!(chain_root("x = big { "), "big");
        assert_eq!(chain_root("where "), "where");
        assert_eq!(chain_root("a.b:sort("), "a");
    }

    #[test]
    fn an_open_string_is_found() {
        assert_eq!(open_string("where 'qty > 5 and c"), Some(6));
        assert_eq!(open_string("where 'qty' "), None);
        assert_eq!(open_string(r#"x = "a\"b"#), Some(4));
    }

    #[test]
    fn commands_and_formats_are_offered() {
        assert_eq!(command(".fo").choices, [".format"]);
        assert_eq!(command(".format c").choices, ["csv"]);
    }
}

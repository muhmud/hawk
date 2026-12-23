//! What Tab offers in the full-screen REPL, worked out on the program's thread, which
//! holds the names an entry can use.
//!
//! word      the text before the cursor that a choice takes the place of, e.g. `cus`
//!           in `orders:select { 'cus`
//! context   what the cursor is in, which decides the choices:
//!             `.for`                        a command
//!             `source('data/or`             a path
//!             `orders:where 'qty > 5 and c` a column of `orders`
//!             `orders:sel`                  a method of what `orders` holds
//!             `ord`                         a name, a function or a keyword
//!
//! receiver  what a method is called on, found from the call chain before the `:`: the
//!           kind of the value its root names, then the kind each call gives, by the
//!           reference, e.g. `store` then `table` for `shop:table("orders"):`
//! about     what is shown beside a choice: the summary of its entry in the reference,
//!           or the kind of value a name holds
//!
//! NOTE: it looks only at the text before the cursor, and runs nothing. A stream's
//! columns come from `Stream::columns_known()`, so for a `select` they are a guess.

use std::collections::HashSet;

use mlua::{AnyUserData, Function, Lua, Table, Value};

use super::super::stream::Stream;
use super::reference;

/// The choices for the word before the cursor.
pub struct Choices {
    pub word: String,
    pub choices: Vec<String>,
    /// What each choice is, or nothing, in the order of `choices`.
    pub about: Vec<String>,
}

/// Where the about of each choice comes from.
enum About {
    Nothing,
    /// The methods or fields of a kind of the reference.
    Members(Option<&'static str>),
    /// The names an entry can use.
    Names,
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
    let before = match before.contains('\n') {
        true => before,
        false => before.trim_start().trim_start_matches('?'),
    };
    let (word, choices, about) = match open_string(before) {
        Some(quote) => {
            let code = &before[..quote];
            let inside = &before[quote + 1..];
            let (word, choices) = match code.trim_end().ends_with("source(") || code.trim_end().ends_with("source") {
                true => paths(inside),
                false => (last_word(inside).to_string(), columns(env, code).unwrap_or_default()),
            };
            (word, choices, About::Nothing)
        }
        None => {
            let word = last_word(before);
            let ahead = before[..before.len() - word.len()].trim_end();
            match ahead.chars().last() {
                Some(':') => {
                    let kind = receiver(env, ahead[..ahead.len() - 1].trim_end());
                    (
                        word.to_string(),
                        methods(env, kind),
                        About::Members(kind.or(Some("stream"))),
                    )
                }
                Some('.') => {
                    let owner = last_word(ahead[..ahead.len() - 1].trim_end());
                    let kind = reference::members(owner).next().map(|entry| entry.kind);
                    (word.to_string(), fields(env, owner), About::Members(kind))
                }
                _ if word.is_empty() => (String::new(), Vec::new(), About::Nothing),
                _ => (word.to_string(), names(lua, env), About::Names),
            }
        }
    };
    let mut choices: Vec<String> = choices
        .into_iter()
        .filter(|choice| choice.starts_with(&word) && *choice != word)
        .collect();
    choices.sort();
    choices.dedup();
    let about = choices.iter().map(|choice| describe(env, &about, choice)).collect();
    Choices { word, choices, about }
}

/// The reference's entry for what the cursor is on, as the side panel shows it: the
/// name it is just after, or else the innermost named call it is inside, e.g. `where`
/// of a stream for `orders:where(|qty > `.
pub fn entry(env: &Table, before: &str) -> Option<String> {
    let before = match before.contains('\n') {
        true => before,
        false => before.trim_start().trim_start_matches('?'),
    };
    let named = |ahead: &str, name: &str| match ahead.chars().last() {
        Some(':') => reference::method(
            receiver(env, ahead[..ahead.len() - 1].trim_end()).unwrap_or("stream"),
            name,
        ),
        Some('.') => reference::method(last_word(ahead[..ahead.len() - 1].trim_end()), name),
        _ => reference::function(name),
    };
    let word = last_word(before);
    let found = named(before[..before.len() - word.len()].trim_end(), word).filter(|_| !word.is_empty());
    let found = found.or_else(|| {
        opened(before).into_iter().find_map(|at| {
            let ahead = before[..at].trim_end();
            let name = last_word(ahead);
            named(ahead[..ahead.len() - name.len()].trim_end(), name).filter(|_| !name.is_empty())
        })
    });
    found.map(|entry| entry.shown(true))
}

/// Where the brackets that are open at the end of `text` opened, innermost first, e.g.
/// 2 and 1 for `f({ id = g(1), `. Brackets in strings are not told apart.
fn opened(text: &str) -> Vec<usize> {
    let mut found = Vec::new();
    let mut depth = 0;
    for (at, letter) in text.char_indices().rev() {
        match letter {
            ')' | '}' | ']' => depth += 1,
            '(' | '{' | '[' if depth > 0 => depth -= 1,
            '(' | '{' => found.push(at),
            _ => {}
        }
    }
    found
}

/// The names an entry has made that hold hawk's values, each with its kind, and a
/// stream's columns where they are known, e.g. `orders  stream  id, customer, qty`.
/// `builtin` are the names a program starts with, which are left out.
pub fn scope(env: &Table, builtin: &HashSet<String>) -> Vec<String> {
    let mut found: Vec<(String, &str, String)> = env
        .pairs::<String, Value>()
        .flatten()
        .filter(|(name, _)| !builtin.contains(name))
        .filter_map(|(name, value)| {
            let kind = reference::kind_of_value(&value)?;
            let columns = match &value {
                Value::UserData(data) if data.is::<Stream>() => known(data).map(|columns| columns.join(", ")),
                _ => None,
            };
            Some((name, kind, columns.unwrap_or_default()))
        })
        .collect();
    found.sort();
    let widest = found.iter().map(|(name, _, _)| name.len()).max().unwrap_or(0);
    found
        .into_iter()
        .map(|(name, kind, columns)| format!("{name:widest$}  {kind}  {columns}").trim_end().to_string())
        .collect()
}

/// What `choice` is, as `about` gives it.
fn describe(env: &Table, about: &About, choice: &str) -> String {
    match about {
        About::Nothing | About::Members(None) => String::new(),
        About::Members(Some(kind)) => reference::method(kind, choice)
            .map(|entry| entry.summary())
            .unwrap_or_default(),
        About::Names => {
            let value = env.get::<Value>(choice).unwrap_or(Value::Nil);
            let function = reference::function(choice).filter(|_| !matches!(value, Value::UserData(_)));
            match (function, reference::kind_of_value(&value)) {
                (Some(entry), _) => entry.summary(),
                (None, Some(kind)) => format!("a {kind}"),
                (None, None) => reference::function(choice)
                    .map(|entry| entry.summary())
                    .unwrap_or_default(),
            }
        }
    }
}

/// The kind of what the call chain `code` ends in gives, e.g. `table` for
/// `shop:table("orders")` where `shop` holds a store.
fn receiver(env: &Table, code: &str) -> Option<&'static str> {
    let links = chain(code);
    let (root, calls) = links.split_first()?;
    let mut kind = match env.get::<Value>(root.as_str()).ok()? {
        Value::Function(_) => reference::function(root)?.gives?,
        value => reference::kind_of_value(&value)?,
    };
    for call in calls {
        kind = reference::method(kind, call)?.gives?;
    }
    Some(kind)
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
            about: Vec::new(),
        },
        Some(_) => Choices {
            word: String::new(),
            choices: Vec::new(),
            about: Vec::new(),
        },
        None => Choices {
            word: line.to_string(),
            choices: COMMANDS
                .iter()
                .filter(|command| command.starts_with(line) && **command != line)
                .map(|command| command.to_string())
                .collect(),
            about: Vec::new(),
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
/// `x = orders:where(|qty > 1|):select {`.
fn chain_root(code: &str) -> String {
    chain(code).into_iter().next().unwrap_or_default()
}

/// The names of the call chain that `code` ends in, from its root, e.g. `orders`,
/// `where` and `select` for `x = orders:where(|qty > 1|):select {`. Brackets are
/// skipped as wholes.
fn chain(code: &str) -> Vec<String> {
    let letters: Vec<char> = code.chars().collect();
    let mut at = letters.len();
    let mut links = Vec::new();
    loop {
        while at > 0 && letters[at - 1].is_whitespace() {
            at -= 1;
        }
        if at == 0 {
            break;
        }
        match letters[at - 1] {
            '(' | '{' if links.is_empty() => at -= 1,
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
                links.push(letters[at..end].iter().collect::<String>());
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
    links.reverse();
    links
}

/// The methods of `kind`, or of a stream when it is not known.
fn methods(env: &Table, kind: Option<&str>) -> Vec<String> {
    if let Some(kind) = kind {
        return reference::members(kind).map(|entry| entry.name.to_string()).collect();
    }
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
    let mut names = methods(env, None);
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
    fn the_links_of_a_chain_are_found() {
        assert_eq!(chain("x = shop:table(\"t\"):rows()"), ["shop", "table", "rows"]);
        assert_eq!(
            chain("orders:where(|qty > 1|):select { "),
            ["orders", "where", "select"]
        );
        assert_eq!(chain("json.decode"), ["json", "decode"]);
    }

    #[test]
    fn methods_are_those_of_what_the_chain_gives() {
        let lua = Lua::new();
        let env = lua.create_table().unwrap();
        let session = std::rc::Rc::new(super::super::super::plan::Session::new(env.clone(), None, None));
        let input = Stream::source(&session, crate::format::Source::default());
        super::super::super::define(&lua, &env, &session, &input).unwrap();
        lua.load("shop = store()").set_environment(env.clone()).exec().unwrap();
        let offered = choices(&lua, &env, "shop:table(\"t\"):up");
        assert_eq!(offered.choices, ["update", "upgrade", "upsert"]);
        assert!(
            offered.about[0].starts_with("Changes the fields"),
            "{:?}",
            offered.about
        );
        let offered = choices(&lua, &env, "shop:re");
        assert_eq!(offered.choices, ["reader", "readers", "repartition"]);
        let offered = choices(&lua, &env, "source('x'):hea");
        assert_eq!(offered.choices, ["head"]);
        let offered = choices(&lua, &env, "?json.de");
        assert_eq!(offered.choices, ["decode"]);
        let offered = choices(&lua, &env, "sho");
        assert_eq!(offered.about, ["a store"]);
        let offered = choices(&lua, &env, "source");
        assert!(offered.choices.is_empty());
        let offered = choices(&lua, &env, "sourc");
        assert!(offered.about[0].starts_with("Opens a file"), "{:?}", offered.about);
    }

    #[test]
    fn the_entry_is_that_of_the_name_or_the_call_at_the_cursor() {
        let lua = Lua::new();
        let env = lua.create_table().unwrap();
        let session = std::rc::Rc::new(super::super::super::plan::Session::new(env.clone(), None, None));
        let input = Stream::source(&session, crate::format::Source::default());
        super::super::super::define(&lua, &env, &session, &input).unwrap();
        let builtin: HashSet<String> = env.pairs::<String, Value>().flatten().map(|(name, _)| name).collect();
        lua.load("shop = store(); people = from { { id = 1, name = 'a' } }")
            .set_environment(env.clone())
            .exec()
            .unwrap();
        let shown = |before: &str| entry(&env, before).unwrap_or_default();
        assert!(shown("shop:table(\"t\"):rows():where(|qty > ").starts_with("where (Streams)"));
        assert!(shown("shop:table(\"t\"):upsert").starts_with("upsert (What a table does)"));
        assert!(shown("x = sum").starts_with("sum (Aggregates)"));
        assert!(shown("json.decode").starts_with("decode (JSON)"));
        assert!(shown("shop:table(\"t\"):upsert({ id = f(1), ").starts_with("upsert (What a table does)"));
        assert_eq!(opened("f({ id = g(1), "), [2, 1]);
        assert_eq!(entry(&env, "x = 1"), None);
        assert_eq!(scope(&env, &builtin), ["people  stream  id, name", "shop    store"]);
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

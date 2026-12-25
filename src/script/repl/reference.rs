//! hawk's reference, `docs/src/reference.md`, read into entries that the REPL shows: in
//! `?name`, beside Tab's choices, while a function is called, and in the side panel.
//!
//! entry      a `###` heading of the reference, its signatures and its text, e.g. `where`
//! kind       what an entry belongs to: the id of its `##` section, as `stream` in
//!            `## Streams {#stream}`
//! form       one line of an entry's code block, e.g. `s:where(condition) --> stream`
//! receiver   how a form is called: on its own (`source(path)`), as a method
//!            (`s:where(...)`), or as a field of a table (`json.decode(text)`)
//! gives      the kind a call gives back, after `-->` in its form, e.g. `stream`
//! guide      the chapters of `docs/src`, from which `??name` shows the parts that
//!            name an entry
//!
//! NOTE: the format of `reference.md` is what `read()` takes. The test
//! `every_name_has_an_entry` holds it to the names a program has.

use std::sync::OnceLock;

use mlua::{Table, Value};

/// How an entry is called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Receiver {
    Function,
    Method,
    Field,
}

/// One entry of the reference.
#[derive(Debug)]
pub struct Entry {
    pub kind: &'static str,
    /// The title of the entry's section, e.g. `Streams`.
    pub section: &'static str,
    pub name: &'static str,
    pub receiver: Receiver,
    /// The lines of its first code block, without what they give.
    pub forms: Vec<&'static str>,
    /// The lines of the code block after its text, which runs on the names `.sample`
    /// makes.
    pub example: Vec<&'static str>,
    pub gives: Option<&'static str>,
    /// Its paragraphs, as the reference writes them.
    pub text: String,
    /// The chapter its "See" link names, e.g. `stores.md`.
    pub chapter: Option<&'static str>,
}

impl Entry {
    /// What follows the name in the first form, up to an ` or ` that begins another
    /// call, e.g. `(condition)` for `s:where(condition)`, and `(row)` for
    /// `t:update(row) or t:update(filter, changes)`.
    pub fn signature(&self) -> &'static str {
        let form = self.forms.first().copied().unwrap_or_default();
        let after = match form.find(self.name) {
            Some(at) => &form[at + self.name.len()..],
            None => "",
        };
        match after.split(" or ").next() {
            Some(first) if after.contains(" or ") && first.ends_with(')') => first.trim(),
            _ => after.trim(),
        }
    }

    /// The first sentence of its text.
    pub fn summary(&self) -> String {
        let text = plain(&self.text, true);
        let text = text.split("\n\n").next().unwrap_or_default();
        match text.find(". ") {
            Some(at) => text[..=at].to_string(),
            None => text.to_string(),
        }
    }

    /// The entry as `?name` shows it, with the lines of each paragraph `joined` or as
    /// the reference breaks them.
    pub fn shown(&self, joined: bool) -> String {
        let mut shown = format!("{} ({})\n\n", self.name, self.section);
        for form in &self.forms {
            shown.push_str(&format!("    {form}\n"));
        }
        if let Some(gives) = self.gives {
            shown.push_str(&format!("    --> {gives}\n"));
        }
        shown.push('\n');
        shown.push_str(&plain(&self.text, joined));
        shown.push('\n');
        if !self.example.is_empty() {
            shown.push_str("\nFor example:\n\n");
            for line in &self.example {
                shown.push_str(&format!("    {line}\n"));
            }
        }
        shown
    }
}

const TEXT: &str = include_str!("../../../docs/src/reference.md");

/// The chapters of the guide, by file name. An entry whose "See" link names a chapter
/// missing here has no part of the guide for `??name`.
const GUIDE: &[(&str, &str)] = &[
    ("aggregates.md", include_str!("../../../docs/src/aggregates.md")),
    ("combining.md", include_str!("../../../docs/src/combining.md")),
    ("databases.md", include_str!("../../../docs/src/databases.md")),
    ("flow.md", include_str!("../../../docs/src/flow.md")),
    ("formats.md", include_str!("../../../docs/src/formats.md")),
    (
        "inputs-and-outputs.md",
        include_str!("../../../docs/src/inputs-and-outputs.md"),
    ),
    ("introduction.md", include_str!("../../../docs/src/introduction.md")),
    ("mirrors.md", include_str!("../../../docs/src/mirrors.md")),
    ("missing-values.md", include_str!("../../../docs/src/missing-values.md")),
    ("numbers.md", include_str!("../../../docs/src/numbers.md")),
    ("parts.md", include_str!("../../../docs/src/parts.md")),
    ("programs.md", include_str!("../../../docs/src/programs.md")),
    ("repl.md", include_str!("../../../docs/src/repl.md")),
    ("requests.md", include_str!("../../../docs/src/requests.md")),
    ("schemas.md", include_str!("../../../docs/src/schemas.md")),
    ("serving.md", include_str!("../../../docs/src/serving.md")),
    ("sql.md", include_str!("../../../docs/src/sql.md")),
    ("stores.md", include_str!("../../../docs/src/stores.md")),
    ("transactions.md", include_str!("../../../docs/src/transactions.md")),
    ("types.md", include_str!("../../../docs/src/types.md")),
];

/// The kind of each of hawk's userdata, by the name of its Rust type.
///
/// NOTE: a userdata missing here is offered no methods. `every_name_has_an_entry` finds
/// those of the values it makes.
const KINDS: &[(&str, &str)] = &[
    ("Stream", "stream"),
    ("RemoteStream", "stream"),
    ("Aggregate", "aggregate"),
    ("Pattern", "pattern"),
    ("Typed", "value"),
    ("Types", "types"),
    ("LuaSchema", "schema"),
    ("LuaStore", "store"),
    ("LuaTable", "table"),
    ("LuaColumns", "columns"),
    ("LuaView", "view"),
    ("LuaReader", "reader"),
    ("RemoteReader", "reader"),
    ("Follower", "follower"),
    ("LuaLogs", "logs"),
    ("LuaLogsAt", "logs-at"),
    ("Server", "server"),
    ("Peers", "server"),
    ("Databases", "server"),
    ("Timer", "timer"),
    ("HttpClient", "client"),
    ("Remote", "remote"),
    ("RemoteTable", "remote-table"),
    ("Pending", "reply"),
    ("LuaDatabase", "database"),
    ("LuaManager", "manager"),
    ("Running", "transaction"),
];

/// The kind of a userdata whose Rust type is called `type_name`.
pub fn kind_of(type_name: &str) -> Option<&'static str> {
    KINDS.iter().find(|(name, _)| *name == type_name).map(|(_, kind)| *kind)
}

/// Every entry, in the order of the reference.
pub fn entries() -> &'static [Entry] {
    static ENTRIES: OnceLock<Vec<Entry>> = OnceLock::new();
    ENTRIES.get_or_init(|| read(TEXT))
}

/// The entry for calling `name` on its own: a function's, or else a stream's method,
/// as each works on `input`.
pub fn function(name: &str) -> Option<&'static Entry> {
    let entries = entries();
    entries
        .iter()
        .find(|entry| entry.name == name && entry.receiver == Receiver::Function)
        .or_else(|| method("stream", name))
}

/// The entry for the method or field `name` of `kind`.
pub fn method(kind: &str, name: &str) -> Option<&'static Entry> {
    entries()
        .iter()
        .find(|entry| entry.kind == kind && entry.name == name && entry.receiver != Receiver::Function)
}

/// The methods and fields of `kind`.
pub fn members(kind: &str) -> impl Iterator<Item = &'static Entry> + '_ {
    entries()
        .iter()
        .filter(move |entry| entry.kind == kind && entry.receiver != Receiver::Function)
}

/// Every entry called `name`, functions first.
pub fn named(name: &str) -> Vec<&'static Entry> {
    let mut found: Vec<&Entry> = entries().iter().filter(|entry| entry.name == name).collect();
    found.sort_by_key(|entry| entry.receiver != Receiver::Function);
    found
}

/// What `?` alone shows: the sections and the names in each.
pub fn contents() -> String {
    let mut shown = String::from("?name shows an entry, ?value:name a method of what a name holds, and\n");
    shown.push_str("??name the parts of the guide that name it.\n\n");
    let mut section = "";
    let mut line = String::new();
    for entry in entries() {
        if entry.section != section {
            if !line.is_empty() {
                shown.push_str(&format!("{line}\n"));
            }
            section = entry.section;
            line = format!("{section}:");
        }
        line.push(' ');
        line.push_str(entry.name);
    }
    shown.push_str(&format!("{line}\n"));
    shown
}

/// The kind of what `value` holds, if it is one of hawk's userdata.
pub fn kind_of_value(value: &Value) -> Option<&'static str> {
    match value {
        Value::UserData(data) => kind_of(&data.type_name().ok()?.to_string_lossy()),
        _ => None,
    }
}

/// What `?asked` or `??asked` shows, where `asked` is a name, `kind:name`, or
/// `value:name` for a value that `env` holds, as `orders:where`. A value alone lists
/// the methods of what it holds. Each entry found is a text of its own.
pub fn help(env: &Table, asked: &str) -> Vec<String> {
    let (deep, asked) = match asked.strip_prefix('?') {
        Some(rest) => (true, rest.trim()),
        None => (false, asked.trim()),
    };
    if asked.is_empty() {
        return vec![contents()];
    }
    let found: Vec<&Entry> = match asked.split_once([':', '.']) {
        Some((owner, name)) => {
            let kind = match env.get::<Value>(owner) {
                Ok(Value::Table(_)) | Err(_) | Ok(Value::Nil) => Some(owner),
                Ok(value) => kind_of_value(&value),
            };
            kind.and_then(|kind| method(kind, name)).into_iter().collect()
        }
        None => {
            if let Some(kind) = env.get::<Value>(asked).ok().as_ref().and_then(kind_of_value) {
                return vec![listed(asked, kind)];
            }
            named(asked)
        }
    };
    if found.is_empty() {
        return vec![format!("nothing in the reference is called {asked}; ? lists what is\n")];
    }
    match deep {
        false => found.iter().map(|entry| entry.shown(false)).collect(),
        true => found
            .iter()
            .map(|entry| guide(entry).unwrap_or_else(|| format!("the guide does not name {}\n", entry.name)))
            .collect(),
    }
}

/// The methods of `kind`, which the value `name` holds, with what each does.
fn listed(name: &str, kind: &str) -> String {
    let members: Vec<&Entry> = members(kind).collect();
    let section = members.first().map_or(kind, |entry| entry.section);
    let widest = members.iter().map(|entry| entry.name.len()).max().unwrap_or(0);
    let mut shown = format!("{name} is a {kind}. {section}:\n\n");
    for entry in members {
        shown.push_str(&format!("  {:widest$}  {}\n", entry.name, entry.summary()));
    }
    shown
}

/// The parts of the chapter an entry links to that name it, as `??name` shows them:
/// each top-level item or paragraph in which it is written as code.
pub fn guide(entry: &Entry) -> Option<String> {
    let chapter = entry.chapter?;
    let (_, text) = GUIDE.iter().find(|(file, _)| *file == chapter)?;
    let named = |block: &str| {
        let name = entry.name;
        [
            format!("`{name}"),
            format!(":{name}"),
            format!(".{name}"),
            format!("{name}("),
        ]
        .iter()
        .any(|needle| {
            block.match_indices(needle.as_str()).any(|(at, _)| {
                let after = block[at + needle.len()..].chars().next();
                !after.is_some_and(|letter| letter.is_alphanumeric() || letter == '_') || needle.ends_with('(')
            })
        })
    };
    let title = text.lines().next().unwrap_or_default().trim_start_matches("# ");
    let found: Vec<String> = blocks(text).into_iter().filter(|block| named(block)).collect();
    if found.is_empty() {
        return None;
    }
    Some(format!(
        "{title} ({chapter})\n\n{}\n",
        plain(&found.join("\n\n"), false)
    ))
}

/// The top-level blocks of a chapter: each item of a list with what is indented under
/// it, and each paragraph, with the code that follows it.
fn blocks(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut block = String::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            block.push_str(line);
            block.push('\n');
            continue;
        }
        let starts = !fenced && (line.starts_with("- ") || line.starts_with('#') || line.is_empty());
        let indented = line.starts_with(' ') || fenced;
        if starts || (!indented && block.is_empty()) {
            if !block.trim().is_empty() {
                found.push(block.trim_end().to_string());
            }
            block.clear();
        }
        if line.starts_with('#') {
            continue;
        }
        if !line.is_empty() || fenced {
            block.push_str(line);
            block.push('\n');
        }
    }
    if !block.trim().is_empty() {
        found.push(block.trim_end().to_string());
    }
    found
}

/// Markdown made plain for the terminal: links reduced to their text, and code blocks
/// indented without their fences. `joined` joins the lines of a paragraph or an item,
/// for a screen that wraps them to its width.
pub fn plain(text: &str, joined: bool) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut fenced = false;
    // Whether the last line is prose that the next may continue.
    let mut open = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            open = false;
            continue;
        }
        let trimmed = line.trim_start();
        if fenced {
            lines.push(format!("    {line}"));
        } else if joined && open && !trimmed.is_empty() && !trimmed.starts_with("- ") && !trimmed.starts_with('|') {
            let last = lines.last_mut().expect("an open line");
            last.push(' ');
            last.push_str(&unlinked(trimmed));
        } else {
            lines.push(unlinked(line));
            open = !trimmed.is_empty() && !trimmed.starts_with('|');
        }
    }
    lines.join("\n")
}

/// `line` with each `[text](target)` reduced to `text`.
fn unlinked(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find("](").map(|at| open + at) else {
            break;
        };
        let Some(end) = rest[close..].find(')').map(|at| close + at) else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push_str(&rest[open + 1..close]);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Reads the entries of the reference's text.
fn read(text: &'static str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut section = ("", "");
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(heading) = line.strip_prefix("## ") {
            section = match heading.rsplit_once(" {#") {
                Some((title, id)) => (title, id.trim_end_matches('}')),
                None => (heading, heading),
            };
            continue;
        }
        let Some(name) = line.strip_prefix("### ") else {
            continue;
        };
        let mut forms = Vec::new();
        let mut example = Vec::new();
        let mut blocks = 0;
        let mut gives = None;
        let mut paragraphs: Vec<&str> = Vec::new();
        let mut fenced = false;
        while let Some(next) = lines.peek() {
            if next.starts_with("## ") || next.starts_with("### ") {
                break;
            }
            let next = lines.next().unwrap_or_default();
            if next.starts_with("```") {
                fenced = !fenced;
                blocks += usize::from(fenced);
                continue;
            }
            match fenced {
                true if blocks > 1 => example.push(next),
                true => {
                    let (form, given) = match next.split_once(" --> ") {
                        Some((form, given)) => (form, Some(given.trim())),
                        None => (next, None),
                    };
                    forms.push(form.trim_end());
                    gives = gives.or(given);
                }
                false => paragraphs.push(next),
            }
        }
        let body = paragraphs.join("\n").trim().to_string();
        let chapter = body
            .rfind("](")
            .and_then(|at| body[at + 2..].split([')', '#']).next())
            .filter(|chapter| chapter.ends_with(".md"));
        let chapter =
            chapter.and_then(|chapter| GUIDE.iter().find(|(file, _)| *file == chapter).map(|(file, _)| *file));
        let first = forms.first().copied().unwrap_or_default();
        let receiver = match first.strip_prefix(name) {
            Some(rest) if !rest.starts_with(':') => Receiver::Function,
            _ if first.contains(&format!(":{name}")) => Receiver::Method,
            _ => Receiver::Field,
        };
        entries.push(Entry {
            kind: section.1,
            section: section.0,
            name,
            receiver,
            forms,
            example,
            gives,
            text: body,
            chapter,
        });
    }
    entries
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use mlua::Lua;

    use super::super::super::plan::Session;
    use super::super::super::stream::Stream;
    use super::*;
    use crate::format::Source;

    #[test]
    fn entries_are_read_with_their_kinds_and_signatures() {
        let source = function("source").unwrap();
        assert_eq!(source.receiver, Receiver::Function);
        assert_eq!(source.gives, Some("stream"));
        assert!(source.signature().starts_with("(path, {"), "{}", source.signature());
        let where_ = method("stream", "where").unwrap();
        assert_eq!(where_.receiver, Receiver::Method);
        assert_eq!(where_.signature(), "(condition, { name = aggregate:over(column) })");
        assert!(
            where_.summary().starts_with("The rows for which"),
            "{}",
            where_.summary()
        );
        assert_eq!(where_.chapter, Some("programs.md"));
        assert_eq!(function("where").map(|entry| entry.kind), Some("stream"));
        assert_eq!(method("json", "decode").unwrap().receiver, Receiver::Field);
        assert_eq!(method("table", "update").unwrap().signature(), "(row)");
        assert_eq!(function("env").unwrap().receiver, Receiver::Function);
        assert_eq!(
            function("from").unwrap().signature(),
            "{ { column = value, ... }, ... }"
        );
    }

    #[test]
    fn every_kind_that_a_call_gives_has_a_section() {
        let kinds: Vec<&str> = entries().iter().map(|entry| entry.kind).collect();
        for entry in entries() {
            if let Some(gives) = entry.gives {
                assert!(
                    kinds.contains(&gives),
                    "{} gives {gives}, which has no section",
                    entry.name
                );
            }
        }
        for (_, kind) in KINDS {
            assert!(kinds.contains(kind), "{kind} has no section");
        }
    }

    #[test]
    fn the_guide_gives_the_parts_that_name_an_entry() {
        let drop = method("columns", "drop").unwrap();
        let shown = guide(drop).unwrap();
        assert!(shown.starts_with("Stores (stores.md)"), "{shown}");
        assert!(shown.contains("drops the rows whose `order` value"), "{shown}");
        assert!(!shown.contains("]("), "{shown}");
        assert_eq!(
            plain(
                "A [link](x.md) and\nmore.\n\n- an item\n  goes on\n\n```lua\nx = 1\n```",
                true
            ),
            "A link and more.\n\n- an item goes on\n\n    x = 1"
        );
    }

    /// Each global function of a program, and each method of what it makes, has an entry.
    #[test]
    fn every_name_has_an_entry() {
        let lua = Lua::new();
        let env = lua.create_table().unwrap();
        let session = Rc::new(Session::new(env.clone(), None, None));
        let input = Stream::source(&session, Source::default());
        super::super::super::define(&lua, &env, &session, &input).unwrap();
        let mut missing = Vec::new();
        for (name, value) in env.pairs::<String, Value>().flatten() {
            let Value::Table(table) = value else {
                if function(&name).is_none() {
                    missing.push(name);
                }
                continue;
            };
            for (field, _) in table.pairs::<String, Value>().flatten() {
                if method(&name, &field).is_none() {
                    missing.push(format!("{name}.{field}"));
                }
            }
        }
        let made: Vec<Value> = lua
            .load(
                r#"
                local shop = store()
                local sc = schema({ id = types.integer, ts = types.timestamp }, { key = "id" })
                local t = shop:table("t", sc)
                local c = shop:table("c", schema({ ts = types.timestamp }), { engine = "columns", order = "ts" })
                local api = serve "http://:0"
                local peers = serve "hawk://:0"
                local made = { input, shop, t, c, shop:view("v", function() return t:rows() end), count(),
                  matching, sc, decimal("1.5"), api, every("1h", function() end), connect("http://localhost:1"),
                  peers, logs({}) }
                api:stop()
                peers:stop()
                return made
                "#,
            )
            .set_environment(env.clone())
            .eval()
            .unwrap();
        for value in made {
            let Value::UserData(data) = value else { continue };
            let type_name = data.type_name().unwrap().to_string_lossy();
            let Some(kind) = kind_of(&type_name) else {
                missing.push(type_name);
                continue;
            };
            let Ok(Value::Table(index)) = data.metatable().unwrap().get::<Value>("__index") else {
                continue;
            };
            for (name, _) in index.pairs::<String, Value>().flatten() {
                if !name.starts_with("__") && method(kind, &name).is_none() {
                    missing.push(format!("{kind}:{name}"));
                }
            }
        }
        assert!(missing.is_empty(), "no entry in docs/src/reference.md for {missing:?}");
    }

    /// The kinds whose examples need files, a network or a server, which are compiled
    /// and not run.
    const NOT_RUN: [&str; 16] = [
        "serving",
        "server",
        "request",
        "timer",
        "client",
        "response",
        "remote",
        "remote-table",
        "reply",
        "database",
        "manager",
        "transaction",
        "follower",
        "logs",
        "logs-at",
        "archive",
    ];

    /// The entries of other kinds whose examples are compiled and not run, by `kind:name`.
    const NOT_RUN_ENTRIES: [&str; 18] = [
        "functions:input",
        "functions:at",
        "functions:source",
        "functions:exit",
        "functions:workers",
        "stream:threads",
        "stream:write",
        "stream:live",
        "store-functions:store",
        "store-functions:mirror",
        "store-functions:logs",
        "store-functions:transactions",
        "store:upgrade",
        "store:repartition",
        "store:archive",
        "store:base",
        "store:promote",
        "table:upgrade",
    ];

    /// Whether `typed` is whole Lua that compiles as an entry of the REPL, as `enter()`
    /// compiles it.
    fn compiled(lua: &Lua, env: &Table, typed: &str) -> anyhow::Result<bool> {
        let program = super::super::super::Program {
            name: "=entry".to_string(),
            text: super::super::syntax::top_level_globals(typed),
        };
        match super::super::super::compile(lua, &program, env) {
            Err(mlua::Error::SyntaxError {
                incomplete_input: true, ..
            }) => Ok(false),
            Err(error) => Err(error.into()),
            Ok(_) => Ok(true),
        }
    }

    /// Every entry has an example, which runs on the names `.sample` makes, a line at a
    /// time as the REPL takes piped entries.
    #[test]
    fn every_example_runs() {
        let mut failed = Vec::new();
        for entry in entries() {
            let named = format!("{}:{}", entry.kind, entry.name);
            if entry.example.is_empty() {
                failed.push(format!("{named} has no example"));
                continue;
            }
            let lua = Lua::new();
            let env = lua.create_table().unwrap();
            let session = Rc::new(Session::new(env.clone(), None, None));
            let input = Stream::source(&session, Source::default());
            super::super::super::define(&lua, &env, &session, &input).unwrap();
            let run = !NOT_RUN.contains(&entry.kind) && !NOT_RUN_ENTRIES.contains(&named.as_str());
            super::super::sample(&lua, &env, &session).unwrap();
            crate::io::show_on(Some(Box::new(|_| {})));
            let mut typed = String::new();
            for line in &entry.example {
                typed.push_str(line);
                typed.push('\n');
                let entered = match run {
                    true => super::super::enter(&lua, &env, &session, &input, &typed),
                    false => compiled(&lua, &env, &typed),
                };
                match entered {
                    Ok(false) => continue,
                    Ok(true) => typed.clear(),
                    Err(error) => {
                        failed.push(format!("{named}: {}", super::super::super::message(&error)));
                        break;
                    }
                }
                session.forget();
            }
            crate::io::show_on(None);
            if !typed.is_empty() && failed.last().is_none_or(|last| !last.starts_with(&named)) {
                failed.push(format!("{named}: the example is not whole Lua"));
            }
        }
        assert!(failed.is_empty(), "{}", failed.join("\n"));
    }
}

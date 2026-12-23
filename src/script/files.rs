//! The file tools of `hawk mcp`: `run`, which runs a hawk program over files as the
//! command line does, and `describe`, which shows what a file holds. Each call has a
//! Lua state of its own, so nothing a call defines is seen by the next.
//!
//! Glossary:
//!   call      one use of a tool, with its arguments, e.g.
//!             `run { program = "where |qty > 1|", files = { "orders.csv" } }`
//!   answer    what a call writes to standard output, as text, cut at `bytes`
//!   cut       an answer that reached `bytes`, whose run was stopped there
//!   structure the names and types of nested values, e.g.
//!             `{ package: list of { name: text } }`
//!
//! NOTE: a call sees the names of a program less `DENIED`, and Lua's functions that
//! have no effect, as a model's query does. Its files are confined by
//! `crate::io::confine()`, which `hawk mcp` calls.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use mlua::{Lua, MultiValue, Value};

use super::model;
use super::plan::Session;
use super::stream::Stream;
use super::Program;
use crate::format::{Format, Source};
use crate::io::{Input, Shown};

/// A row of a file, or a value nested in one.
type Row = crate::value::Value<'static>;

/// The names of a program that a call does not see: those that reach stores, servers,
/// the process or its environment.
///
/// NOTE: a name that `define()` gains and that reaches any of these has to be added.
const DENIED: [&str; 12] = [
    "archive", "connect", "env", "every", "exit", "logs", "mcp", "mirror", "response", "serve", "star", "store",
];

/// The most bytes an answer has when a call does not say.
pub(super) const BYTES: usize = 32 << 10;

/// The most bytes of rows that `describe()` reads to work out a structure.
const SAMPLE: usize = 16 << 20;

/// The most bytes of a structure, and the most levels, fields of an object and items of
/// a list that it is made from.
const STRUCTURE: usize = 4 << 10;
const DEEPEST: usize = 6;
const FIELDS: usize = 40;
const ITEMS: usize = 100;

/// How a call reads its files and writes its answer.
pub(super) struct Options {
    /// The format of standard output: CSV unless the call asks for another.
    pub output: Format,
    /// The format of the files, if not that of their extensions.
    pub input: Option<Format>,
    pub bytes: usize,
}

/// The answer of `program` run over `files`, or why it failed. One that was cut ends
/// with a note that says so.
pub(super) fn run(program: &str, files: &[String], options: &Options) -> Result<String, String> {
    let (mut text, cut) = answer(program, files, options)?;
    if cut {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!(
            "(cut at {} bytes; filter, aggregate or head() the rows, or ask for more bytes)\n",
            options.bytes
        ));
    }
    Ok(text)
}

/// The answer of `program` run over `files`, and whether it was cut. A cut answer ends
/// after its last whole line, or inside its first if that alone is over `bytes`.
fn answer(program: &str, files: &[String], options: &Options) -> Result<(String, bool), String> {
    let lua = Lua::new();
    lua.gc_set_mode(mlua::prelude::LuaGcMode::Generational(Default::default()));
    let failed = |error: mlua::Error| super::message(&error.into());
    super::forgive_nil(&lua).map_err(failed)?;
    let env = lua.create_table().map_err(failed)?;
    let session = Rc::new(Session::new(env.clone(), None, Some(options.output)));
    let inputs: Vec<Input> = files.iter().map(|file| Input::named(file)).collect();
    for input in &inputs {
        crate::io::admit(input).map_err(|error| format!("{error:#}"))?;
    }
    let input = match inputs.is_empty() {
        true => Stream::from(&session, lua.create_table().map_err(failed)?).map_err(failed)?,
        false => Stream::source(
            &session,
            Source {
                inputs,
                format: options.input,
                ..Default::default()
            },
        ),
    };
    super::define(&lua, &env, &session, &input).map_err(failed)?;
    for name in DENIED {
        env.raw_set(name, Value::Nil).map_err(failed)?;
    }
    let allowed = lua.create_table().map_err(failed)?;
    super::library(&lua, &allowed).map_err(failed)?;
    let meta = lua.create_table().map_err(failed)?;
    meta.set("__index", allowed).map_err(failed)?;
    env.set_metatable(Some(meta)).map_err(failed)?;
    let answer = Rc::new(RefCell::new(Vec::new()));
    let cut = Rc::new(Cell::new(false));
    let (shown, most, over) = (answer.clone(), options.bytes, cut.clone());
    crate::io::show_on(Some(Box::new(move |text: Shown| {
        let Shown::Text(text) = text else {
            return;
        };
        let mut shown = shown.borrow_mut();
        shown.extend_from_slice(text.as_bytes());
        if shown.len() > most && !over.replace(true) {
            crate::io::cancel(true);
        }
    })));
    let generation = model::watch(model::TIMEOUT);
    lua.set_memory_limit(lua.used_memory().saturating_add(model::MEMORY))
        .map_err(failed)?;
    lua.set_hook(
        mlua::HookTriggers::new().every_nth_instruction(10_000),
        |_, _| match crate::io::cancelled() {
            true => Err(mlua::Error::runtime(crate::io::CANCELLED)),
            false => Ok(mlua::VmState::Continue),
        },
    )
    .map_err(failed)?;
    let program = Program {
        name: "=program".to_string(),
        text: program.to_string(),
    };
    let ran = (|| -> anyhow::Result<()> {
        let returned = super::compile(&lua, &program, &env)?.call::<MultiValue>(())?;
        super::show(&lua, &input, returned)?;
        session.execute()?;
        session.forget();
        Ok(())
    })();
    let expired = model::expired(generation);
    model::unwatch();
    crate::io::show_on(None);
    let mut answer = std::mem::take(&mut *answer.borrow_mut());
    match ran {
        _ if expired => Err(format!(
            "the program ran past its limit of {}",
            model::seconds(model::TIMEOUT)
        )),
        _ if cut.get() => {
            answer.truncate(most);
            if let Some(end) = answer.iter().rposition(|byte| *byte == b'\n') {
                answer.truncate(end + 1);
            }
            Ok((whole(&answer), true))
        }
        Err(error) => Err(super::message(&error)),
        Ok(()) => Ok((String::from_utf8_lossy(&answer).into_owned(), false)),
    }
}

/// What `file` holds: its format, its columns and its first rows as JSON. Rows that do not
/// fit in `BYTES` are described by their structure instead; see `structure()`.
pub(super) fn describe(file: &str, input: Option<Format>) -> Result<String, String> {
    let source = Source {
        inputs: vec![Input::named(file)],
        format: input,
        ..Default::default()
    };
    let options = Options {
        output: Format::Json,
        input,
        bytes: SAMPLE,
    };
    let (text, cut) = answer("head(5)", &[file.to_string()], &options)?;
    // A row that was cut does not parse, and is the last.
    let rows: Vec<Row> = text.lines().map_while(|line| serde_json::from_str(line).ok()).collect();
    let rows: Vec<&Row> = rows.iter().collect();
    let columns = match names(&rows) {
        names if !names.is_empty() => names.join(", "),
        _ if rows.iter().any(|row| matches!(row, Row::Array(_))) => "none, so fields are read by position".to_string(),
        _ => source
            .peek_columns()
            .map_or("unknown".to_string(), |columns| columns.join(", ")),
    };
    let held = match (cut || text.len() > BYTES, rows.is_empty()) {
        (false, _) => format!("first rows:\n{text}"),
        (true, false) => format!(
            "structure of the first rows, which are too large to show:\n{}\n",
            structure(&rows)
        ),
        (true, true) => format!("the first row is over {SAMPLE} bytes, too large to show\n"),
    };
    Ok(format!(
        "format: {}\ncolumns: {}\n{held}",
        source.format().name(),
        shortened(&columns, BYTES / 4)
    ))
}

/// The names of the fields of the objects among `values`, in the order they are met.
fn names<'a>(values: &[&'a Row]) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    let fields = values.iter().filter_map(|value| match value {
        Row::Object(fields) => Some(fields.iter()),
        _ => None,
    });
    fields
        .flatten()
        .map(|(name, _)| name.as_str())
        .filter(|name| seen.insert(*name))
        .collect()
}

/// The structure of `values`, as deep as fits in `STRUCTURE` bytes, e.g.
/// `{ version: number, package: list of { name: text, version: text } }`.
fn structure(values: &[&Row]) -> String {
    let shapes = (1..=DEEPEST).rev().map(|depth| shape(values, depth));
    let mut shapes = shapes.skip_while(|shape| shape.len() > STRUCTURE);
    shapes.next().unwrap_or_else(|| shortened(&shape(values, 1), STRUCTURE))
}

/// The structure that `values` have between them, down to `depth` levels of nesting.
/// An object shows its first `FIELDS` fields, and a list is judged by its first `ITEMS`
/// items.
fn shape(values: &[&Row], depth: usize) -> String {
    let mut kinds: Vec<String> = Vec::new();
    let mut objects = Vec::new();
    let mut items = Vec::new();
    let mut lists = false;
    for value in values {
        let kind = match value {
            Row::Null => continue,
            Row::Object(_) => {
                objects.push(*value);
                continue;
            }
            Row::Array(list) => {
                lists = true;
                items.extend(list.iter().take(ITEMS));
                continue;
            }
            Row::Bool(_) => "boolean",
            Row::Str(_) | Row::Text(_) => "text",
            Row::Int(_) | Row::Float(_) | Row::Scalar(_) => "number",
        };
        if !kinds.iter().any(|known| known == kind) {
            kinds.push(kind.to_string());
        }
    }
    if !objects.is_empty() {
        kinds.push(match depth {
            0 => "object".to_string(),
            _ => fields(&objects, depth),
        });
    }
    if lists {
        kinds.push(match (depth, items.is_empty()) {
            (0, _) | (_, true) => "list".to_string(),
            _ => format!("list of {}", shape(&items, depth - 1)),
        });
    }
    match kinds.is_empty() {
        true => "null".to_string(),
        false => kinds.join(" or "),
    }
}

/// The fields of `objects`, each with its `shape()`.
fn fields(objects: &[&Row], depth: usize) -> String {
    let names = names(objects);
    let mut shown: Vec<String> = names
        .iter()
        .take(FIELDS)
        .map(|name| {
            let values: Vec<&Row> = objects.iter().filter_map(|object| member(object, name)).collect();
            format!("{name}: {}", shape(&values, depth - 1))
        })
        .collect();
    if names.len() > FIELDS {
        shown.push(format!("and {} more", names.len() - FIELDS));
    }
    match shown.is_empty() {
        true => "{}".to_string(),
        false => format!("{{ {} }}", shown.join(", ")),
    }
}

fn member<'a>(object: &'a Row, name: &str) -> Option<&'a Row> {
    let Row::Object(fields) = object else {
        return None;
    };
    fields.iter().find(|(field, _)| field == name).map(|(_, value)| value)
}

/// `text`, or as much of it as fits in `most` bytes and "...".
fn shortened(text: &str, most: usize) -> String {
    match text.len() > most {
        true => format!("{}...", whole(&text.as_bytes()[..most])),
        false => text.to_string(),
    }
}

/// The text of `bytes`, less a character that its end divides.
fn whole(bytes: &[u8]) -> String {
    let end = match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => bytes.len(),
    };
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

//! The file tools of `hawk mcp`: `run`, which runs a hawk program over files as the
//! command line does, and `describe`, which shows what a file holds. Each call has a
//! Lua state of its own, so nothing a call defines is seen by the next.
//!
//! Glossary:
//!   call      one use of a tool, with its arguments, e.g.
//!             `run { program = "where |qty > 1|", files = { "orders.csv" } }`
//!   answer    what a call writes to standard output, as text, cut at `bytes`
//!   cut       an answer that reached `bytes`, whose run was stopped there
//!
//! NOTE: a call sees the names of a program less `DENIED`, and Lua's functions that
//! have no effect, as a model's query does. Its files are confined by
//! `crate::io::confine()`, which `hawk mcp` calls.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use mlua::{Lua, MultiValue, Value};

use super::model;
use super::plan::Session;
use super::stream::Stream;
use super::Program;
use crate::format::{Format, Source};
use crate::io::{Input, Shown};

/// The names of a program that a call does not see: those that reach stores, servers,
/// the process or its environment.
///
/// NOTE: a name that `define()` gains and that reaches any of these has to be added.
const DENIED: [&str; 9] = [
    "archive", "env", "every", "exit", "logs", "mcp", "response", "serve", "store",
];

/// The most bytes an answer has when a call does not say.
pub(super) const BYTES: usize = 32 << 10;

/// How a call reads its files and writes its answer.
pub(super) struct Options {
    /// The format of standard output: CSV unless the call asks for another.
    pub output: Format,
    /// The format of the files, if not that of their extensions.
    pub input: Option<Format>,
    pub bytes: usize,
}

/// The answer of `program` run over `files`, or why it failed.
pub(super) fn run(program: &str, files: &[String], options: &Options) -> Result<String, String> {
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
            let end = answer[..most.min(answer.len())]
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |end| end + 1);
            answer.truncate(end);
            let mut answer = String::from_utf8_lossy(&answer).into_owned();
            answer.push_str(&format!(
                "(cut at {most} bytes; filter, aggregate or head() the rows, or ask for more bytes)\n"
            ));
            Ok(answer)
        }
        Err(error) => Err(super::message(&error)),
        Ok(()) => Ok(String::from_utf8_lossy(&answer).into_owned()),
    }
}

/// What `file` holds: its format, its columns where they are known without reading it,
/// and its first rows as JSON.
pub(super) fn describe(file: &str, input: Option<Format>) -> Result<String, String> {
    let source = Source {
        inputs: vec![Input::named(file)],
        format: input,
        ..Default::default()
    };
    let options = Options {
        output: Format::Json,
        input,
        bytes: BYTES,
    };
    let rows = run("head(5)", &[file.to_string()], &options)?;
    let columns = source
        .peek_columns()
        .map_or("unknown until read".to_string(), |columns| columns.join(", "));
    Ok(format!(
        "format: {}\ncolumns: {columns}\nfirst rows:\n{rows}",
        source.format().name()
    ))
}

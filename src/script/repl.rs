//! The interactive mode, `hawk --repl`: reads Lua a line at a time and shows what each
//! entry gives.
//!
//! entry     what is run at once: one line, or several when the first lines are not yet
//!           whole Lua, e.g. an unclosed `{`.
//! command   an entry that starts with `.`, which hawk handles itself, e.g. `.format csv`.

use std::path::PathBuf;
use std::rc::Rc;

use anyhow::Result;
use mlua::{Lua, Table, Value};
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;

use super::plan::Session;
use super::stream::Stream;
use super::{assign, compile, define, forgive_nil, Program};
use crate::format::{Format, Source};
use crate::grid;

const HELP: &str = "\
Type Lua, as in a hawk program. An entry that gives a stream, or a table of columns,
shows its rows. Any other value is printed.

  where 'total > 10'                      rows of the input files
  orders = source('orders.csv')           a name is kept for later entries
  orders { 'customer', n = count() }      (a local is not; leave out `local`)
  codes = from { { code = 1, name = 'a' } } a stream of the rows of a table

Every entry reads its files again. `orders = source('orders.csv'):snapshot()` reads
them once, at the first entry that shows it, and holds the rows for later entries.

An entry that is not yet whole Lua carries on to the next line; Ctrl-C drops it.

  .format NAME     show results as table, box, csv, json or text
  .help            this text
  .quit            leave, as does Ctrl-D";

/// Where entries are remembered between runs: `.hawk_history` in the home directory.
fn history() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".hawk_history"))
}

/// Runs one entry and shows what it gives. Returns false if the entry is not yet whole.
fn enter(lua: &Lua, env: &Table, session: &Session, input: &Stream, entry: &str) -> Result<bool> {
    let program = Program {
        name: "=entry".to_string(),
        text: entry.to_string(),
    };
    let function = match compile(lua, &program, env) {
        Err(mlua::Error::SyntaxError {
            incomplete_input: true, ..
        }) => return Ok(false),
        function => function?,
    };
    match function.call::<Value>(())? {
        Value::Nil => {}
        Value::Table(columns) => input.select(lua, columns)?.print(),
        Value::UserData(stream) if stream.is::<Stream>() => stream.borrow::<Stream>()?.print(),
        other => println!("{}", other.to_string()?),
    }
    session.execute()?;
    Ok(true)
}

/// Handles a command, and returns whether to leave.
fn command(session: &Session, command: &str) -> bool {
    let mut words = command.split_whitespace();
    match (words.next(), words.next()) {
        (Some(".quit" | ".exit"), None) => return true,
        (Some(".help"), None) => println!("{HELP}"),
        (Some(".format"), Some(name)) => match Format::named(name) {
            Some(Format::Sqlite) | None => eprintln!("hawk: {name} is not a format to show results in"),
            Some(format) => session.show_as(format),
        },
        _ => eprintln!("hawk: unknown command; see .help"),
    }
    false
}

/// Reads and runs entries until the user leaves. `input` is the predefined stream, and
/// `first` a program to run before the first entry. Results are drawn as a table unless
/// `output` gives another format.
pub fn run(
    first: Option<&Program>,
    input: Source,
    header: Option<bool>,
    output: Option<Format>,
    vars: &[(String, String)],
) -> Result<()> {
    let lua = Lua::new();
    // NOTE: Lua does not see the memory a userdata holds outside it, such as the
    // digits of a decimal, and its incremental collector lets millions of dead ones
    // pile up. The generational one collects them young.
    lua.gc_set_mode(mlua::prelude::LuaGcMode::Generational(Default::default()));
    forgive_nil(&lua)?;
    let env = lua.create_table()?;
    let session = Rc::new(Session::new(env.clone(), header, Some(output.unwrap_or(Format::Table))));
    let input = Stream::source(&session, input);
    define(&lua, &env, &session, &input)?;
    assign(&lua, &env, vars)?;
    grid::show_footer(true);
    if let Some(first) = first {
        compile(&lua, first, &env)?.call::<()>(())?;
        session.execute()?;
        session.forget();
    }
    let mut editor = DefaultEditor::new()?;
    if let Some(history) = history() {
        let _ = editor.load_history(&history);
    }
    let mut entry = String::new();
    loop {
        let line = match editor.readline(if entry.is_empty() { "hawk> " } else { "  ... " }) {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => {
                entry.clear();
                continue;
            }
            Err(ReadlineError::Eof) => break,
            Err(error) => return Err(error.into()),
        };
        if entry.is_empty() && line.trim().is_empty() {
            continue;
        }
        if entry.is_empty() && line.trim_start().starts_with('.') {
            let _ = editor.add_history_entry(line.trim());
            match command(&session, line.trim()) {
                true => break,
                false => continue,
            }
        }
        entry.push_str(&line);
        entry.push('\n');
        match enter(&lua, &env, &session, &input, &entry) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(error) => {
                let error = format!("{error:#}");
                eprintln!("hawk: {}", error.split("\nstack traceback:").next().unwrap_or(&error));
            }
        }
        session.forget();
        let _ = editor.add_history_entry(entry.trim_end());
        entry.clear();
    }
    if let Some(history) = history() {
        let _ = editor.save_history(&history);
    }
    Ok(())
}

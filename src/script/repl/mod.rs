//! The interactive mode, `hawk --repl`: reads Lua and shows what each entry gives. On a
//! terminal it takes the whole screen (`screen`); otherwise, as when entries are piped
//! in, it reads them a line at a time.
//!
//! entry     what is run at once: one line, or several when the first lines are not yet
//!           whole Lua, e.g. an unclosed `{`.
//! command   an entry that starts with `.`, which hawk handles itself, e.g. `.format csv`.
//! log       the access-log lines and failures of the servers an entry started, which
//!           `.log` shows; see `Log`.

mod clipboard;
mod complete;
mod history;
mod input;
mod reference;
mod screen;
mod signatures;
mod syntax;
mod tips;
mod vi;

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use mlua::{HookTriggers, Lua, MultiValue, Table, Value, VmState};
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;

use super::plan::Session;
use super::stream::Stream;
use super::{assign, compile, define, forgive_nil, show, Program};
use crate::format::{Format, Source};
use crate::grid;

const HELP: &str = "\
Type Lua, as in a hawk program. An entry that gives a stream, or a table of columns,
shows its rows. Another table is shown as JSON, and any other value is printed.

  where 'total > 10'                      rows of the input files
  orders = source('orders.csv')           a name is kept for later entries
  orders { 'customer', n = count() }      (a local is kept too)
  codes = from { { code = 1, name = 'a' } } a stream of the rows of a table

Every entry reads its files again. `orders = source('orders.csv'):snapshot()` reads
them once, at the first entry that shows it, and holds the rows for later entries.

Enter runs an entry once it is whole Lua; Alt-Enter starts a new line. Tab completes
names, methods, columns and paths. Up and Down
go through earlier entries, Ctrl-R searches them, and Ctrl-E edits the entry in
$EDITOR. Ctrl-X shows the last table on the whole screen, where / searches, y copies and
[ and ] go to other tables. Ctrl-C stops an entry.

`serve()` and `every()` work between entries: a route or server defined again replaces
the one before, and `api:stop()` or `timer:stop()` ends one.

  .format NAME     show results as table, csv, json, text or another format
  .mouse           the mouse wheel scrolls, on or off; when on, Shift selects text
  .vi              vi keys on or off; `set editing-mode vi` in ~/.inputrc keeps them on
  .panel           the help panel, on or off, as F2 does: a tip, the entry for what
                   the cursor is on or things to try, and the names you have made
  .log             the last lines the servers logged
  .sample          names to try things on: orders, customers, shop, stock and ticks
  ?name            what a function or method takes and does, with an example; ? alone
                   lists them
  ??name           the parts of the guide that name it
  .help            this text
  .quit            leave, as does Ctrl-D

Settings, such as `panel = false` under [repl] to start with the panel hidden, are
read from hawk/config.toml in $XDG_CONFIG_HOME, or else in ~/.config.";

/// Where entries are remembered between runs: `.hawk_history` in the home directory.
fn history() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".hawk_history"))
}

/// Runs one entry and shows what it gives. Returns false if the entry is not yet whole.
fn enter(lua: &Lua, env: &Table, session: &Session, input: &Stream, entry: &str) -> Result<bool> {
    let program = Program {
        name: "=entry".to_string(),
        text: syntax::top_level_globals(entry),
    };
    let function = match compile(lua, &program, env) {
        Err(mlua::Error::SyntaxError {
            incomplete_input: true, ..
        }) => return Ok(false),
        function => function?,
    };
    let values = function.call::<MultiValue>(())?;
    show(lua, input, as_values(lua, env, input, values)?)?;
    session.execute()?;
    Ok(true)
}

/// `values` with each table that is not columns for `show()` written as JSON, as
/// `stock:get("pen")` gives `{"item":"pen","qty":120}`. A table is columns while there
/// are files to read, its values are names, positions, functions or userdata that is
/// not a value such as a date, and it lists a column or has a function or such
/// userdata, e.g. `{ "customer", n = count() }`.
///
/// NOTE: with files to read, a list of text, as `keys()` gives, is taken as columns.
fn as_values(lua: &Lua, env: &Table, input: &Stream, values: MultiValue) -> Result<MultiValue> {
    let step = |value: &Value| match value {
        Value::Function(_) => true,
        Value::UserData(_) => reference::kind_of_value(value) != Some("value"),
        _ => false,
    };
    let columns = |table: &Table| {
        let pairs: Vec<(Value, Value)> = table.pairs::<Value, Value>().flatten().collect();
        input.has_inputs()
            && pairs
                .iter()
                .all(|(_, value)| matches!(value, Value::String(_) | Value::Integer(_)) || step(value))
            && (table.raw_len() > 0 || pairs.iter().any(|(_, value)| step(value)))
    };
    let encode: mlua::Function = env.get::<Table>("json")?.get("encode")?;
    let mut shown = MultiValue::new();
    for value in values {
        shown.push_back(match value {
            Value::Table(table) if !columns(&table) => match encode.call::<String>(table.clone()) {
                Ok(text) if text.len() <= 100 => Value::String(lua.create_string(text)?),
                Ok(_) => encode.call::<Value>((table, true))?,
                Err(_) => Value::Table(table),
            },
            value => value,
        });
    }
    Ok(shown)
}

/// The names the reference's examples run on, which `.sample` makes.
const SAMPLE: &str = include_str!("sample.lua");

/// Makes the names of `SAMPLE`, replacing any of the same name.
fn sample(lua: &Lua, env: &Table, session: &Session) -> Result<()> {
    let program = Program {
        name: "=sample".to_string(),
        text: SAMPLE.to_string(),
    };
    compile(lua, &program, env)?.call::<()>(())?;
    session.execute()?;
    Ok(())
}

/// What a command does.
enum Done {
    Nothing,
    Leave,
    Show(String),
    /// Entries from the reference; see `Shown::Help`.
    Help(Vec<String>),
}

/// The last lines the servers logged, newest last.
type Log = RefCell<VecDeque<String>>;

/// The most lines `Log` keeps.
const LOGGED: usize = 1000;

/// Handles a command, or a question of the reference that starts with `?`.
fn command(lua: &Lua, session: &Session, env: &Table, log: &Log, command: &str) -> Result<Done> {
    if let Some(asked) = command.strip_prefix('?') {
        return Ok(Done::Help(reference::help(env, asked)));
    }
    let mut words = command.split_whitespace();
    Ok(match (words.next(), words.next()) {
        (Some(".quit" | ".exit"), None) => Done::Leave,
        (Some(".help"), None) => Done::Show(format!("{HELP}\n")),
        (Some(".sample"), None) => {
            sample(lua, env, session)?;
            Done::Show(
                "orders and customers are streams. shop is a store,\n\
                 stock a table of it and ticks a column table of it.\n\
                 The examples of ?name run on these.\n"
                    .to_string(),
            )
        }
        (Some(".format"), Some(name)) => match Format::named(name) {
            Some(Format::Sqlite) | None => anyhow::bail!("{name} is not a format to show results in"),
            Some(format) => {
                session.show_as(format);
                Done::Nothing
            }
        },
        (Some(".log"), None) => {
            let log = log.borrow();
            match log.is_empty() {
                true => Done::Show("nothing is logged; servers log here what they answer\n".to_string()),
                false => Done::Show(log.iter().map(|line| format!("{line}\n")).collect()),
            }
        }
        (Some(".mouse"), None) => Done::Show("the mouse is for the full screen\n".to_string()),
        (Some(".panel"), None) => Done::Show("the panel is for the full screen\n".to_string()),
        (Some(".vi"), None) => {
            Done::Show("vi keys follow `set editing-mode vi` in ~/.inputrc when input is not a terminal\n".to_string())
        }
        _ => anyhow::bail!("unknown command; see .help"),
    })
}

/// What the screen asks of the program's thread.
pub enum Request {
    Run(String),
    /// The choices for the word before the cursor, given the text before it, and a
    /// number to tell the answer by.
    Complete(String, u64),
    /// Something for the servers or timers an entry started.
    Serve(crate::server::Event),
    /// The reference's entry for what the cursor is on, given the text before it, and a
    /// number to tell the answer by.
    About(String, u64),
    /// The names that entries have made, for the side panel.
    Scope,
}

/// What the program's thread tells the screen.
pub enum Event {
    /// The names of hawk's functions and methods, given once at the start.
    Names(Vec<String>),
    /// The choices for a `Request::Complete` of the same number.
    Choices(complete::Choices, u64),
    /// The entry for a `Request::About` of the same number, if there is one.
    About(Option<String>, u64),
    /// The names that entries have made, each with its kind, as `complete::scope()`
    /// gives them.
    Scope(Vec<String>),
    Shown(crate::io::Shown),
    Error(String),
    /// A server answered a request, or a request or timer failed.
    Logged {
        failed: bool,
    },
    /// An entry is done, after `took`. `quit` says it was `.quit`, and `held` gives
    /// the bytes snapshots hold and the budget.
    Done {
        took: Duration,
        quit: bool,
        held: (usize, usize),
        /// The format `.format` chose, if any.
        format: Option<&'static str>,
    },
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
    let builtin: HashSet<String> = env.pairs::<String, Value>().flatten().map(|(name, _)| name).collect();
    let full = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if !full {
        super::serve::refuse(&lua);
    }
    assign(&lua, &env, vars)?;
    grid::show_footer(true);
    if let Some(first) = first {
        compile(&lua, first, &env)?.call::<()>(())?;
        session.execute()?;
        session.forget();
    }
    if full {
        return full_screen(&lua, &env, &session, &input, &builtin);
    }
    lines(&lua, &env, &session, &input)
}

/// Runs entries from the full-screen REPL, which runs on a thread of its own, until it
/// ends. `builtin` are the names a program starts with.
fn full_screen(lua: &Lua, env: &Table, session: &Rc<Session>, input: &Stream, builtin: &HashSet<String>) -> Result<()> {
    let (requests, entries) = mpsc::channel::<Request>();
    let (events, received) = mpsc::channel::<Event>();
    let _ = events.send(Event::Names(complete::hawk_names(env)));
    let served = requests.clone();
    let screen = std::thread::spawn(move || screen::run(requests, received));
    let log = Rc::new(Log::default());
    super::serve::embed(lua, {
        let log = log.clone();
        let events = events.clone();
        move |note| {
            use super::serve::Note;
            let (line, failed) = match note {
                Note::Serving(line) => {
                    crate::io::show(crate::io::Shown::Text(format!("{line}\n")));
                    return;
                }
                Note::Answered(line) => (line, false),
                Note::Failed(line) => (line, true),
            };
            let mut log = log.borrow_mut();
            if log.len() == LOGGED {
                log.pop_front();
            }
            log.push_back(line);
            let _ = events.send(Event::Logged { failed });
        }
    });
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        |_, _| match crate::io::cancelled() {
            true => Err(mlua::Error::runtime(crate::io::CANCELLED)),
            false => Ok(VmState::Continue),
        },
    )?;
    let mut forwarding = forward(&served);
    for request in entries {
        let entry = match request {
            Request::Run(entry) => entry,
            Request::Serve(event) => {
                crate::io::cancel(false);
                super::serve::between(lua, session, event);
                continue;
            }
            Request::Complete(before, number) => {
                let _ = events.send(Event::Choices(complete::choices(lua, env, &before), number));
                continue;
            }
            Request::About(before, number) => {
                let _ = events.send(Event::About(complete::entry(env, &before), number));
                continue;
            }
            Request::Scope => {
                let _ = events.send(Event::Scope(complete::scope(env, builtin)));
                continue;
            }
        };
        crate::io::cancel(false);
        crate::io::show_on(Some(Box::new({
            let events = events.clone();
            move |shown| {
                let _ = events.send(Event::Shown(shown));
            }
        })));
        let started = Instant::now();
        let mut quit = false;
        let outcome = match entry.trim_start().starts_with(['.', '?']) {
            true => command(lua, session, env, &log, entry.trim()).map(|done| match done {
                Done::Leave => quit = true,
                Done::Show(text) => crate::io::show(crate::io::Shown::Text(text)),
                Done::Help(text) => crate::io::show(crate::io::Shown::Help(text)),
                Done::Nothing => {}
            }),
            false => match enter(lua, env, session, input, &format!("{entry}\n")) {
                Ok(true) => Ok(()),
                Ok(false) => Err(anyhow::anyhow!("the entry is not whole Lua")),
                Err(error) => Err(error),
            },
        };
        if let Err(error) = outcome {
            let _ = events.send(Event::Error(format!("hawk: {}", super::message(&error))));
        }
        session.forget();
        if !forwarding {
            forwarding = forward(&served);
        }
        let _ = events.send(Event::Done {
            took: started.elapsed(),
            quit,
            held: crate::blocks::held(),
            format: session.shown_as().map(Format::name),
        });
        if quit {
            break;
        }
    }
    crate::io::show_on(None);
    lua.remove_hook();
    match screen.join() {
        Ok(result) => result,
        Err(_) => anyhow::bail!("the screen of the REPL stopped"),
    }
}

/// Sends the events of the servers and timers that entries started to the REPL's
/// thread as requests, once something has started one. Gives whether it has.
fn forward(served: &Sender<Request>) -> bool {
    let Some(events) = crate::server::take_events() else {
        return false;
    };
    let served = served.clone();
    std::thread::spawn(move || {
        for event in events {
            if served.send(Request::Serve(event)).is_err() {
                return;
            }
        }
    });
    true
}

/// Reads entries a line at a time, as when they are piped in.
fn lines(lua: &Lua, env: &Table, session: &Session, input: &Stream) -> Result<()> {
    let mode = match vi::Vi::wanted() {
        true => rustyline::EditMode::Vi,
        false => rustyline::EditMode::Emacs,
    };
    let mut editor = DefaultEditor::with_config(rustyline::Config::builder().edit_mode(mode).build())?;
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
        if entry.is_empty() && line.trim_start().starts_with(['.', '?']) {
            let _ = editor.add_history_entry(line.trim());
            match command(lua, session, env, &Log::default(), line.trim()) {
                Ok(Done::Leave) => break,
                Ok(Done::Show(text)) => print!("{text}"),
                Ok(Done::Help(entries)) => print!("{}", entries.join("\n")),
                Ok(Done::Nothing) => {}
                Err(error) => eprintln!("hawk: {error}"),
            }
            continue;
        }
        entry.push_str(&line);
        entry.push('\n');
        match enter(lua, env, session, input, &entry) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(error) => eprintln!("hawk: {}", super::message(&error)),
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

//! The parts of a program, each of which has a Lua on a thread of its own, and `workers()`.
//!
//! Glossary:
//!   part     an -f file, or what follows a line such as `-- hawk::api` up to the next one
//!   copy     one of the Luas of a part that called `workers(n)`, which each run all of it
//!   up       of a Lua that has run its part to the end, and answers events from then on
//!
//! The Luas start one at a time, each once the one before is up, so a part can rely on the
//! tables and servers of those before it. They share no variables. What they share is kept by
//! `store::shared` and `addresses`.
//!
//! NOTE: a program with one part and no copies runs on the main thread, and nothing is shared.

use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;

use anyhow::{anyhow, bail, Context, Result};
use mlua::{Lua, Table, Value};

use super::Program;
use crate::addresses;
use crate::format::{Format, Source};
use crate::io::{self, Input, Stopper};
use crate::server::{self, Left};
use crate::store::{shared, turn};

/// See the glossary.
pub struct Part {
    /// The name of its marker, or the path of its file.
    name: String,
    program: Program,
}

impl Part {
    pub fn program(self) -> Program {
        self.program
    }
}

/// What every Lua of the program is given.
struct Given {
    header: Option<bool>,
    output: Option<Format>,
    vars: Vec<(String, String)>,
}

/// The part of the program that this thread runs, if it is one that can have copies.
struct Running {
    /// How many copies it has, once it has called `workers()`.
    copies: Option<usize>,
    /// What it called that `workers()` has to come before, e.g. `store`.
    begun: Option<&'static str>,
    /// The first file that the program was given as its input.
    input: Option<String>,
}

thread_local! {
    static RUNNING: RefCell<Option<Running>> = const { RefCell::new(None) };
}

/// The most copies of a part.
const MOST: i64 = 256;

/// What starts a marker.
const MARKER: &str = "hawk::";

/// The name that `line` gives the part after it, if it is a marker.
fn marker(line: &str) -> Option<&str> {
    let name = line.strip_prefix("--")?.trim_start().strip_prefix(MARKER)?;
    Some(name.trim_end())
}

/// The parts of `programs`, each the text of a file.
pub fn split(programs: Vec<Program>) -> Result<Vec<Part>> {
    let mut parts: Vec<Part> = Vec::new();
    let mut add = |part: Part| {
        if parts.iter().any(|known| known.name == part.name) {
            bail!("the program has two parts called {}", part.name);
        }
        parts.push(part);
        Ok(())
    };
    for program in programs {
        let file = program.name.trim_start_matches(['@', '=']).to_string();
        let mut found: Vec<(&str, String)> = Vec::new();
        let mut before = String::new();
        for (at, line) in program.text.split_inclusive('\n').enumerate() {
            let Some(name) = marker(line) else {
                found.last_mut().map_or(&mut before, |(_, text)| text).push_str(line);
                continue;
            };
            let letter = |letter: char| letter.is_ascii_alphanumeric() || letter == '_' || letter == '-';
            if name.is_empty() || !name.chars().all(letter) {
                bail!(
                    "{file}:{}: a part's name has letters, digits, _ and -, e.g. -- hawk::api",
                    at + 1
                );
            }
            // Its lines keep the numbers that they have in the file.
            found.push((name, "\n".repeat(at + 1)));
        }
        if found.is_empty() {
            add(Part { name: file, program })?;
            continue;
        }
        if let Some(line) = code(&before) {
            bail!(
                "{file}:{line}: this comes before the first part, {MARKER}{}, and would be in none. What parts \
                 share goes in a file that each loads with require()",
                found[0].0
            );
        }
        for (name, text) in found {
            let program = Program {
                name: program.name.clone(),
                text,
            };
            add(Part {
                name: name.to_string(),
                program,
            })?;
        }
    }
    Ok(parts)
}

/// The number of the first line of `text` with anything but space and comments, if there is
/// one.
fn code(text: &str) -> Option<usize> {
    let mut left = text;
    loop {
        left = left.trim_start();
        let line = || text[..text.len() - left.len()].matches('\n').count() + 1;
        let Some(comment) = left.strip_prefix("--") else {
            return (!left.is_empty()).then(line);
        };
        // A long comment is `--[[ ... ]]`, with as many `=` between the brackets at both ends.
        let level = comment
            .strip_prefix('[')
            .map(|rest| rest.len() - rest.trim_start_matches('=').len());
        let long = level.filter(|level| comment[1 + level..].starts_with('['));
        let end = match long {
            Some(level) => format!("]{}]", "=".repeat(level)),
            None => "\n".to_string(),
        };
        left = comment.find(&end).map_or("", |at| &comment[at + end.len()..]);
    }
}

/// Gives the program `workers(n)`, which has the part that calls it run as `n` copies. It
/// comes before all that the part opens, serves or listens to.
pub(super) fn define(lua: &Lua, env: &Table) -> mlua::Result<()> {
    env.set(
        "workers",
        lua.create_function(|_, count: Value| {
            let failed = |message: String| Err(mlua::Error::runtime(format!("workers: {message}")));
            let Value::Integer(count @ 1..=MOST) = count else {
                return failed(format!("the number of copies is from 1 to {MOST}"));
            };
            RUNNING.with_borrow_mut(|running| {
                let Some(running) = running else {
                    return failed("the REPL, -u and hawk mcp run one Lua".to_string());
                };
                if let Some(begun) = running.begun {
                    return failed(format!("call it first in the part, before {begun}()"));
                }
                if running.copies.is_some() {
                    return failed("the part has called it already".to_string());
                }
                if let Some(file) = running.input.as_ref().filter(|_| count > 1) {
                    return failed(no_input(file, &format!("the part has {count} copies")));
                }
                running.copies = Some(count as usize);
                if count > 1 {
                    several(&format!("a part with workers({count})"));
                    addresses::share_requests();
                }
                Ok(())
            })
        })?,
    )
}

fn no_input(file: &str, why: &str) -> String {
    format!("{file}: {why}, so none is given the input; read it with source(\"{file}\")")
}

/// Says that the program, which has `what`, has several Luas.
fn several(what: &str) {
    shared::several();
    server::set_up(false);
    io::refuse_stdin(format!("standard input cannot be read by {what}"));
}

/// Notes that the part called `what`, which `workers()` has to come before.
pub(super) fn began(what: &'static str) {
    RUNNING.with_borrow_mut(|running| {
        if let Some(running) = running {
            running.begun.get_or_insert(what);
        }
    });
}

/// `began()`. Fails if the part has copies, as each of them would do what `what` does.
pub(super) fn alone(what: &'static str) -> mlua::Result<()> {
    began(what);
    match copies() {
        1 => Ok(()),
        copies => Err(mlua::Error::runtime(format!(
            "{what}: this part has workers({copies}), so it would run {copies} times; move it to a part without \
             workers()"
        ))),
    }
}

fn copies() -> usize {
    RUNNING.with_borrow(|running| running.as_ref().and_then(|running| running.copies).unwrap_or(1))
}

fn begin(input: Option<String>) {
    RUNNING.set(Some(Running {
        copies: None,
        begun: None,
        input,
    }));
}

/// A Lua on a thread of its own.
struct Started {
    name: String,
    thread: JoinHandle<Ended>,
}

/// How the thread of a Lua ended.
struct Ended {
    result: Result<()>,
    /// What `exit()` gave.
    status: Option<i32>,
    /// `io::gave_a_result()` of the thread.
    gave: bool,
}

/// Runs the Lua of copy `copy`, counted from 1, of `part`, which is part `number`. Returns
/// once it is up, with how many copies the part wants, or fails as it does.
fn start(part: &Arc<Part>, number: usize, copy: usize, given: &Arc<Given>) -> Result<(Started, usize)> {
    let (is_up, up) = mpsc::channel();
    let name = match copy {
        1 => part.name.clone(),
        copy => format!("{} (copy {copy})", part.name),
    };
    let left = Left::new();
    let (part, given, called) = (part.clone(), given.clone(), name.clone());
    let run = move || {
        turn::call_me(&called);
        addresses::enlist(number);
        Stopper::default().obey();
        begin(None);
        let mut reached = false;
        let ran = catch_unwind(AssertUnwindSafe(|| {
            let input = Source {
                inputs: vec![Input::Stdin],
                ..Source::default()
            };
            super::run_then(
                &part.program,
                input,
                given.header,
                given.output,
                &given.vars,
                None,
                || {
                    reached = true;
                    // NOTE: `start()` waits for it for as long as this Lua may fail to come up.
                    let _ = is_up.send(copies());
                    Ok(Some(left))
                },
            )
        }));
        let result = ran.unwrap_or_else(|_| {
            server::stop();
            Err(anyhow!("it panicked"))
        });
        if let (true, Err(error)) = (reached, &result) {
            eprintln!("hawk: {called}: {}", super::message(error));
        }
        Ended {
            result: match reached {
                true => result.map_err(|_| anyhow!("the part {called} failed")),
                false => result.with_context(|| format!("the part {called}")),
            },
            status: io::exit_status(),
            gave: io::gave_a_result(),
        }
    };
    let thread = std::thread::Builder::new()
        .name(format!("hawk-{name}"))
        .stack_size(super::reading::STACK)
        .spawn(run)?;
    let started = Started { name, thread };
    match up.recv() {
        Ok(copies) => Ok((started, copies)),
        Err(_) => {
            ended(vec![started])?;
            bail!("the part did not come up")
        }
    }
}

/// Waits for each of `started` to end, takes over what they gave the process, and fails as the
/// first that did.
fn ended(started: Vec<Started>) -> Result<()> {
    let mut result = Ok(());
    for Started { name, thread } in started {
        let ended = thread.join().unwrap_or_else(|_| Ended {
            result: Err(anyhow!("the part {name} panicked")),
            status: None,
            gave: false,
        });
        if let Some(status) = ended.status {
            io::exit(status);
        }
        if ended.gave {
            io::give_a_result();
        }
        result = result.and(ended.result);
    }
    result
}

/// Starts the copies of `part` after the first, which is up.
fn start_copies(
    part: &Arc<Part>,
    number: usize,
    copies: usize,
    given: &Arc<Given>,
    started: &mut Vec<Started>,
) -> Result<()> {
    for copy in 2..=copies {
        started.push(start(part, number, copy, given)?.0);
    }
    Ok(())
}

/// Runs the program of `parts` with `input` as its input, until every part has ended. The
/// rest is as for `script::run()`.
pub fn run(
    mut parts: Vec<Part>,
    input: Source,
    header: Option<bool>,
    output: Option<Format>,
    vars: &[(String, String)],
) -> Result<()> {
    let file = input
        .inputs
        .iter()
        .find(|input| !matches!(input, Input::Stdin))
        .map(Input::name);
    let given = Arc::new(Given {
        header,
        output,
        vars: vars.to_vec(),
    });
    let mut started = Vec::new();
    let result = if parts.len() == 1 {
        let part = Arc::new(parts.remove(0));
        turn::call_me(&part.name);
        begin(file);
        super::run_then(&part.program, input, header, output, vars, None, || {
            if copies() == 1 {
                return Ok(None);
            }
            let left = Left::new();
            start_copies(&part, 0, copies(), &given, &mut started)?;
            server::set_up(true);
            Ok(Some(left))
        })
    } else {
        if let Some(file) = file {
            bail!(no_input(&file, &format!("there are {} parts", parts.len())));
        }
        several(&format!("a program of {} parts", parts.len()));
        // Until every part has started, those that only listen have something to wait for.
        let _left = Left::new();
        let start_all = || {
            for (number, part) in parts.into_iter().enumerate() {
                let part = Arc::new(part);
                let (first, copies) = start(&part, number, 1, &given)?;
                started.push(first);
                start_copies(&part, number, copies, &given, &mut started)?;
            }
            server::set_up(true);
            Ok(())
        };
        start_all()
    };
    if result.is_err() {
        server::stop();
    }
    result.and(ended(started))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(texts: &[&str]) -> Result<Vec<(String, String)>> {
        let programs = texts.iter().enumerate().map(|(at, text)| Program {
            name: format!("@{at}.lua"),
            text: text.to_string(),
        });
        let parts = split(programs.collect())?;
        Ok(parts.into_iter().map(|part| (part.name, part.program.text)).collect())
    }

    #[test]
    fn a_marker_begins_a_part_whose_lines_keep_their_numbers() {
        let one = parts(&["local a = 1\n-- hawk:api\n-- see hawk::api\n"]).unwrap();
        assert_eq!(one[0].0, "0.lua");
        let text = "-- a comment\n--[==[ a long\n]] one ]==]\n\n-- hawk::api\na()\n--hawk::clean-up  \nb()";
        let two = parts(&[text, "c()"]).unwrap();
        let expected = [
            ("api", "\n\n\n\n\na()\n"),
            ("clean-up", "\n\n\n\n\n\n\nb()"),
            ("1.lua", "c()"),
        ];
        assert_eq!(two, expected.map(|(name, text)| (name.to_string(), text.to_string())));
    }

    #[test]
    fn a_part_without_a_name_of_its_own_and_code_in_none_are_errors() {
        let error = |texts: &[&str]| parts(texts).unwrap_err().to_string();
        assert!(error(&["-- hawk::\n"]).starts_with("0.lua:1: a part's name"));
        assert!(error(&["-- hawk::a b\n"]).starts_with("0.lua:1: a part's name"));
        assert!(error(&["-- hawk::a\n-- hawk::a\n"]).contains("two parts called a"));
        assert!(error(&["-- hawk::a\n", "-- hawk::a\n"]).contains("two parts called a"));
        assert!(error(&["-- x\n\nlocal a\n-- hawk::a\n"]).starts_with("0.lua:3: this comes before"));
        assert!(error(&["--[[ x ]] local a\n-- hawk::a\n"]).starts_with("0.lua:1: this comes before"));
    }
}

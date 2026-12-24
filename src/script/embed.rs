//! hawk's Lua for a program in Rust that runs Lua programs of its own, such as the
//! reports of a server that hawk does not run:
//!
//!   let engine = Engine::new()?;
//!   engine.set("report", engine.lua().create_function(|_, spec: Table| Ok(spec))?)?;
//!   let returned = engine.run(&Program { name: "@sales.lua".into(), text })?;
//!   let rows = engine.stream(&returned[0])?.expect("a stream").collect()?;
//!
//! Glossary:
//!   engine    one Lua with hawk's names, on the thread that made it, e.g. one for each
//!             thread of a server
//!   host      the program in Rust that made an engine, which adds names of its own with
//!             `Engine::set()`, e.g. `report`
//!   process   the names of hawk's that need hawk's own process to run the program:
//!             `serve`, `every`, `workers`, `mcp`, `exit` and `response`. An engine's
//!             programs cannot call them, as nothing would serve or end
//!   limits    how long work in an engine may run, and how much more memory its Lua
//!             may use, before `Engine::limited()` stops it
//!
//! NOTE: an engine holds `Rc`s and a Lua, so it stays on the thread that made it, and so
//! do the streams its programs make.

use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use mlua::{HookTriggers, IntoLua, Lua, Table, Value, VmState};

use super::plan::Session;
use super::stream::Stream;
use super::Program;

/// The names of hawk's that an engine's programs cannot call; see the glossary.
const PROCESS: [&str; 6] = ["serve", "every", "workers", "mcp", "exit", "response"];

pub struct Engine {
    lua: Lua,
    session: Rc<Session>,
}

/// How long work may run, and how much memory its Lua may use beyond what it used
/// before; see `Engine::limited()`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub timeout: Duration,
    pub memory: usize,
}

impl Engine {
    /// An engine whose programs see what a program run by `hawk -f` does, less the
    /// process names, and with an empty `input`.
    ///
    /// NOTE: the thread that makes it obeys a `crate::io::Stopper` of its own from then
    /// on, so that `limited()` stops only the work of this thread.
    pub fn new() -> Result<Engine> {
        crate::io::Stopper::default().obey();
        let lua = Lua::new();
        // NOTE: as in `super::run_then()`, the generational collector frees the many
        // short-lived userdata, such as decimals, that the incremental one lets pile up.
        lua.gc_set_mode(mlua::prelude::LuaGcMode::Generational(Default::default()));
        super::forgive_nil(&lua)?;
        let env = lua.create_table()?;
        let session = Rc::new(Session::new(env.clone(), None, None));
        let input = Stream::from(&session, lua.create_table()?)?;
        super::define(&lua, &env, &session, &input)?;
        for name in PROCESS {
            let refused = lua.create_function(move |_, _: mlua::MultiValue| -> mlua::Result<()> {
                Err(mlua::Error::runtime(format!(
                    "{name}: hawk does not run this program, so it cannot call {name}()"
                )))
            })?;
            env.raw_set(name, refused)?;
        }
        Ok(Engine { lua, session })
    }

    /// The engine's Lua, for the host to make values with.
    pub fn lua(&self) -> &Lua {
        &self.lua
    }

    /// Gives every program the engine runs the name `name`. A function or a callable
    /// table can then be called with a lambda without brackets, as `report |r => ...|`.
    ///
    /// NOTE: the name is a global, which a step that another hawk runs, as of a stream
    /// that `connect("hawk://...")` gives, reads as nil. A program copies what such a
    /// step needs to a local first, e.g. `local least = params.least`.
    pub fn set(&self, name: &str, value: impl IntoLua) -> Result<()> {
        let value = value.into_lua(&self.lua)?;
        if callable(&value)? {
            let functions: Table = self.lua.named_registry_value(super::FUNCTIONS)?;
            functions.raw_set(name, true)?;
        }
        self.session.env().raw_set(name, value)?;
        Ok(())
    }

    /// Runs `program`, writes the streams it registered with `write()`, and gives what
    /// it returned. A program `@path` loads the modules beside it with `require()`.
    ///
    /// NOTE: every program the engine runs shares its globals, so one sees what another
    /// set without `local`.
    pub fn run(&self, program: &Program) -> Result<Vec<Value>> {
        let package: Table = self.lua.globals().get("package")?;
        let path: Value = package.get("path")?;
        super::beside(&self.lua, program)?;
        let returned = super::compile(&self.lua, program, self.session.env())
            .and_then(|function| function.call::<mlua::MultiValue>(()));
        package.set("path", path)?;
        let returned = returned?;
        let ran = self.session.execute();
        self.session.forget();
        ran?;
        Ok(returned.into_iter().collect())
    }

    /// What `work` gives, which may run Lua of the engine's and read its streams, or an
    /// error once it runs past `limits.timeout` or its Lua passes `limits.memory`. The
    /// error says which limit it passed, e.g. "ran past its limit of 2s".
    pub fn limited<T>(&self, limits: Limits, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let watch = super::model::Watch::new(limits.timeout);
        self.lua.set_hook(
            HookTriggers::new().every_nth_instruction(10_000),
            |_, _| match crate::io::cancelled() {
                true => Err(mlua::Error::runtime(crate::io::CANCELLED)),
                false => Ok(VmState::Continue),
            },
        )?;
        let before = self
            .lua
            .set_memory_limit(self.lua.used_memory().saturating_add(limits.memory))?;
        let done = work();
        self.lua.remove_hook();
        self.lua.set_memory_limit(before)?;
        if watch.expired() {
            return Err(anyhow!(
                "ran past its limit of {}",
                super::model::seconds(limits.timeout)
            ));
        }
        done.map_err(|error| match super::model::memory(&error) {
            true => anyhow!("used more than its {} of memory", crate::page::bytes(limits.memory)),
            false => error,
        })
    }

    /// `value` as a stream for Rust to run, if it is a stream, which may be one of
    /// another hawk's, as `connect("hawk://...")` gives.
    pub fn stream(&self, value: &Value) -> Result<Option<crate::stream::Stream>> {
        let Value::UserData(data) = super::remote::local(&self.lua, value.clone())? else {
            return Ok(None);
        };
        Ok(data.borrow::<Stream>().ok().map(|stream| stream.rust()))
    }
}

/// Whether `value` can be called: a function, or a table or userdata with `__call`.
fn callable(value: &Value) -> mlua::Result<bool> {
    Ok(match value {
        Value::Function(_) => true,
        Value::Table(table) => table
            .metatable()
            .is_some_and(|meta| meta.raw_get::<Value>("__call").is_ok_and(|call| !call.is_nil())),
        Value::UserData(data) => data
            .metatable()
            .is_ok_and(|meta| meta.get::<Value>("__call").is_ok_and(|call| !call.is_nil())),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Value as Field;

    fn program(text: &str) -> Program {
        Program {
            name: "=test".to_string(),
            text: text.to_string(),
        }
    }

    fn text(rows: &[Field<'static>]) -> String {
        rows.iter()
            .map(|row| row.text().into_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_program_gives_a_stream_that_rust_runs() {
        let engine = Engine::new().unwrap();
        let returned = engine
            .run(&program(
                r#"from { { c = "uk", n = 2 }, { c = "fr", n = 1 }, { c = "uk", n = 3 } }
                     :select { "c", total = sum "n" }
                     :sort { desc "total" }"#,
            ))
            .unwrap();
        let stream = engine.stream(&returned[0]).unwrap().unwrap();
        assert_eq!(
            text(&stream.collect().unwrap()),
            r#"{"c":"uk","total":5}
{"c":"fr","total":1}"#
        );
    }

    #[test]
    fn a_stream_runs_again_each_time_it_is_read() {
        let engine = Engine::new().unwrap();
        let returned = engine.run(&program("from { { n = 1 }, { n = 2 } }")).unwrap();
        let stream = engine.stream(&returned[0]).unwrap().unwrap();
        assert_eq!(stream.collect().unwrap().len(), 2);
        assert_eq!(stream.collect().unwrap().len(), 2);
    }

    #[test]
    fn a_host_function_takes_a_lambda_without_brackets() {
        let engine = Engine::new().unwrap();
        let twice = engine
            .lua()
            .create_function(|_, f: mlua::Function| f.call::<i64>(21).map(|n| n * 2))
            .unwrap();
        engine.set("twice", twice).unwrap();
        let returned = engine.run(&program("return twice |n => n|")).unwrap();
        assert_eq!(returned[0].as_i64(), Some(42));
    }

    #[test]
    fn a_host_table_reaches_the_program() {
        let engine = Engine::new().unwrap();
        let params = engine.lua().create_table().unwrap();
        params.set("least", 2).unwrap();
        engine.set("params", params).unwrap();
        let returned = engine
            .run(&program(
                "from { { n = 1 }, { n = 2 }, { n = 3 } }:where |n >= params.least|",
            ))
            .unwrap();
        let rows = engine.stream(&returned[0]).unwrap().unwrap().collect().unwrap();
        assert_eq!(text(&rows), "{\"n\":2}\n{\"n\":3}");
    }

    #[test]
    fn a_stream_is_written_as_csv() {
        let engine = Engine::new().unwrap();
        let returned = engine.run(&program(r#"from { { a = 1, b = "x" } }"#)).unwrap();
        let stream = engine.stream(&returned[0]).unwrap().unwrap();
        let body = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        stream
            .write_to(
                crate::io::Shared(body.clone()),
                crate::format::Format::Csv,
                crate::format::Look::default(),
            )
            .unwrap();
        assert_eq!(String::from_utf8(body.lock().unwrap().clone()).unwrap(), "a,b\n1,x\n");
    }

    #[test]
    fn a_program_cannot_serve() {
        let engine = Engine::new().unwrap();
        let error = engine.run(&program(r#"serve "http://:0""#)).unwrap_err();
        assert!(format!("{error:#}").contains("cannot call serve()"), "{error:#}");
    }

    #[test]
    fn a_value_that_is_not_a_stream_is_none() {
        let engine = Engine::new().unwrap();
        let returned = engine.run(&program("return 6 * 7")).unwrap();
        assert!(engine.stream(&returned[0]).unwrap().is_none());
    }

    fn limits(millis: u64, memory: usize) -> Limits {
        Limits {
            timeout: Duration::from_millis(millis),
            memory,
        }
    }

    #[test]
    fn work_past_its_timeout_is_stopped() {
        let engine = Engine::new().unwrap();
        let error = engine
            .limited(limits(200, 64 << 20), || {
                engine.run(&program("while true do end"))?;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "ran past its limit of 0.2s");
        let returned = engine.limited(limits(1000, 64 << 20), || engine.run(&program("return 1")));
        assert!(returned.is_ok(), "the next work starts afresh");
    }

    #[test]
    fn a_stream_past_its_timeout_is_stopped() {
        let engine = Engine::new().unwrap();
        let returned = engine
            .run(&program(
                "return from({ { a = 1 } }):where(function() while true do end end)",
            ))
            .unwrap();
        let error = engine
            .limited(limits(200, 64 << 20), || {
                engine.stream(&returned[0])?.unwrap().collect()
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "ran past its limit of 0.2s");
    }

    #[test]
    fn work_past_its_memory_is_stopped() {
        let engine = Engine::new().unwrap();
        let error = engine
            .limited(limits(5000, 1 << 20), || {
                engine.run(&program("local t = {} for i = 1, 1e7 do t[i] = i end"))?;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "used more than its 1 MB of memory");
    }

    #[test]
    fn a_limit_stops_only_its_own_thread() {
        let busy = std::thread::spawn(|| {
            let engine = Engine::new().unwrap();
            let ran = engine.limited(limits(5000, 64 << 20), || {
                engine.run(&program("local n = 0 for i = 1, 3e7 do n = n + i end return n"))
            });
            ran.map(|_| ()).map_err(|error| error.to_string())
        });
        let engine = Engine::new().unwrap();
        let stopped = engine.limited(limits(50, 64 << 20), || engine.run(&program("while true do end")));
        assert!(stopped.is_err());
        assert_eq!(busy.join().unwrap(), Ok(()));
    }
}

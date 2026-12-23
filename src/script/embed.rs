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
//!
//! NOTE: an engine holds `Rc`s and a Lua, so it stays on the thread that made it, and so
//! do the streams its programs make.

use std::rc::Rc;

use anyhow::Result;
use mlua::{IntoLua, Lua, Table, Value};

use super::plan::Session;
use super::stream::Stream;
use super::Program;

/// The names of hawk's that an engine's programs cannot call; see the glossary.
const PROCESS: [&str; 6] = ["serve", "every", "workers", "mcp", "exit", "response"];

pub struct Engine {
    lua: Lua,
    session: Rc<Session>,
}

impl Engine {
    /// An engine whose programs see what a program run by `hawk -f` does, less the
    /// process names, and with an empty `input`.
    pub fn new() -> Result<Engine> {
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
}

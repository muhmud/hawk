//! Code that a stream runs for each row, which a program in Lua or in Rust gives it.
//!
//! code      a function of Lua, a closure of Rust, or a native expression
//! closure   code of Rust, of one of the shapes `Closure` names
//! native    an expression hawk works out itself; see `native.rs`. Native code that
//!           hawk is unsure of for a row fails, as there is no Lua to leave it to.

use std::rc::Rc;

use anyhow::{bail, Result};

use super::row::{RowFunction, State};
use crate::native;
use crate::record::Row;
use crate::stage::Acted;
use crate::value::Value;

#[derive(Clone)]
pub enum Code {
    Lua(RowFunction),
    Rust(Rc<Closure>),
    Native(native::Expr),
}

/// A closure that maps a row; see `Closure::Map`.
pub type Mapper = dyn Fn(Row<'_>, &mut Vec<Value<'static>>) -> Result<Acted>;

/// A closure of Rust, by what it gives for a row.
pub enum Closure {
    Test(Box<dyn Fn(Row<'_>) -> Result<bool>>),
    Compute(Box<dyn Fn(Row<'_>) -> Result<Value<'static>>>),
    /// What to pass on in place of the row, after the rows it adds to `emitted`; see
    /// `RowFunction::map()`.
    Map(Box<Mapper>),
    /// A value that the expression gives too, for every row it does not give up on.
    Worked(Box<dyn Fn(Row<'_>) -> Result<Value<'static>>>, native::Expr),
    /// A test that gives what the expression gives, for every row, so that a stage may
    /// work the expression out where it can, and a reader of a store's table may find
    /// rows by an index. The test also gives it for a row the expression gives up on,
    /// such as one with a null.
    Exact(Box<dyn Fn(Row<'_>) -> Result<bool>>, native::Expr),
}

impl From<RowFunction> for Code {
    fn from(function: RowFunction) -> Self {
        Code::Lua(function)
    }
}

impl Code {
    /// Whether the row passes, which a value other than nil and false does.
    pub fn test(&self, row: Row<'_>) -> Result<bool> {
        match self {
            Code::Lua(function) => function.test(row),
            Code::Rust(closure) => match &**closure {
                Closure::Test(test) | Closure::Exact(test, _) => test(row),
                Closure::Compute(compute) | Closure::Worked(compute, _) => Ok(truthy(&compute(row)?)),
                Closure::Map(_) => bail!("a closure that maps a row cannot test one"),
            },
            Code::Native(expr) => Ok(truthy(&worked_out(expr, row)?)),
        }
    }

    pub fn compute(&self, row: Row<'_>) -> Result<Value<'static>> {
        match self {
            Code::Lua(function) => function.compute(row),
            Code::Rust(closure) => match &**closure {
                Closure::Test(test) | Closure::Exact(test, _) => Ok(Value::Bool(test(row)?)),
                Closure::Compute(compute) | Closure::Worked(compute, _) => compute(row),
                Closure::Map(_) => bail!("a closure that maps a row cannot give a value"),
            },
            Code::Native(expr) => worked_out(expr, row),
        }
    }

    pub fn map(&self, row: Row<'_>, emitted: &mut Vec<Value<'static>>, dropping: bool) -> Result<Acted> {
        match self {
            Code::Lua(function) => function.map(row, emitted, dropping),
            Code::Rust(closure) => match &**closure {
                Closure::Map(map) => map(row, emitted),
                Closure::Compute(compute) | Closure::Worked(compute, _) => Ok(Acted::Row(compute(row)?)),
                Closure::Test(_) | Closure::Exact(..) => bail!("a closure that tests a row cannot map one"),
            },
            Code::Native(_) => bail!("a native expression cannot map a row"),
        }
    }

    pub fn act(&self, row: Row<'_>, emitted: &mut Vec<Value<'static>>) -> Result<Acted> {
        match self {
            Code::Lua(function) => function.act(row, emitted),
            _ => self.map(row, emitted, true),
        }
    }

    pub fn insert(&self, row: Row<'_>, emitted: &mut Vec<Value<'static>>) -> Result<Acted> {
        match self {
            Code::Lua(function) => function.insert(row, emitted),
            _ => bail!("insert() takes a function of Lua"),
        }
    }

    pub fn end(&self, emitted: &mut Vec<Value<'static>>) -> Result<()> {
        match self {
            Code::Lua(function) => function.end(emitted),
            _ => bail!("finish() takes a function of Lua"),
        }
    }

    pub fn reduce(&self, row: Row<'_>, value: &State) -> Result<()> {
        match self {
            Code::Lua(function) => function.reduce(row, value),
            _ => bail!("reduce() takes a function of Lua"),
        }
    }

    /// What the code works out, where hawk can work it out itself.
    pub fn native(&self) -> Option<native::Expr> {
        match self {
            Code::Lua(function) => function.native(),
            Code::Rust(closure) => match &**closure {
                Closure::Exact(_, expr) | Closure::Worked(_, expr) => Some(expr.clone()),
                _ => None,
            },
            Code::Native(expr) => Some(expr.clone()),
        }
    }

    /// The code with `state` passed to it, which only a function of Lua takes.
    pub fn with_state(self, state: Option<Rc<State>>) -> Self {
        match self {
            Code::Lua(function) => Code::Lua(function.with_state(state)),
            code => code,
        }
    }
}

fn truthy(value: &Value<'_>) -> bool {
    !matches!(value, Value::Null | Value::Bool(false))
}

fn worked_out(expr: &native::Expr, row: Row<'_>) -> Result<Value<'static>> {
    match native::value(expr, row) {
        Some(value) => Ok(value),
        None => bail!("hawk cannot work out this expression for a row; see `native.rs`"),
    }
}

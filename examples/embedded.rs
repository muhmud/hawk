//! Runs a Lua program in hawk's engine from Rust, as a server of reports would, and
//! writes the stream it returns as CSV.
//!
//!   embedded PROGRAM [NAME=VALUE...]
//!
//! Each `NAME=VALUE` is a number in the global `params`, e.g. `least=10`.

use anyhow::{bail, Context, Result};
use hawk::format::{Format, Look};
use hawk::script::embed::Engine;
use hawk::script::Program;

fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let Some(path) = arguments.next() else {
        bail!("usage: embedded PROGRAM [NAME=VALUE...]");
    };
    let engine = Engine::new()?;
    let params = engine.lua().create_table()?;
    for argument in arguments {
        let (name, value) = argument
            .split_once('=')
            .with_context(|| format!("{argument} is not NAME=VALUE"))?;
        let value: f64 = value.parse().with_context(|| format!("{name} is not a number"))?;
        params.set(name, value)?;
    }
    engine.set("params", params)?;
    let text = std::fs::read_to_string(&path).with_context(|| format!("cannot read {path}"))?;
    let returned = engine.run(&Program {
        name: format!("@{path}"),
        text,
    })?;
    let Some(stream) = returned
        .first()
        .map(|value| engine.stream(value))
        .transpose()?
        .flatten()
    else {
        bail!("{path} does not return a stream");
    };
    stream.write_to(std::io::stdout(), Format::Csv, Look::default())
}

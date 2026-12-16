//! Times pipelines over a CSV of orders run as a Rust program, to compare with the same
//! pipelines in Lua; see `bench/rust_or_lua.sh`.
//!
//!   cargo run --release --example rust_or_lua -- orders.csv

use std::time::Instant;

use anyhow::Result;
use hawk::stream::{col, computed, count, sum, Acted, Stream, Value};

fn main() -> Result<()> {
    let path = std::env::args().nth(1).expect("give the path of a CSV of orders");
    let timed = |name: &str, run: &dyn Fn() -> Result<usize>| -> Result<()> {
        let start = Instant::now();
        let rows = run()?;
        println!("{name}: {} ms, {rows} rows", start.elapsed().as_millis());
        Ok(())
    };
    // Counts as `select { n = count() }` does in Lua, so both sides end alike.
    let count = |stream: Stream| -> Result<usize> {
        let rows = stream.select([count().named("n")]).collect()?;
        Ok(match rows.first() {
            Some(Value::Object(fields)) => match fields[0].1 {
                Value::Int(n) => n as usize,
                _ => 0,
            },
            _ => 0,
        })
    };
    timed("read", &|| count(Stream::read(&path)))?;
    timed("filter closure", &|| {
        count(Stream::read(&path).filter(|row| Ok(matches!(row.named("qty").infer(), Value::Int(qty) if qty > 25))))
    })?;
    timed("filter native", &|| {
        count(Stream::read(&path).filter_where("qty > 25")?)
    })?;
    timed("computed column", &|| {
        count(Stream::read(&path).select([computed("value", |row| {
            Ok(match (row.named("qty").infer(), row.named("price").infer()) {
                (Value::Int(qty), Value::Float(price)) => Value::Float(qty as f64 * price),
                _ => Value::Null,
            })
        })]))
    })?;
    timed("map", &|| {
        count(Stream::read(&path).map(|row, _| {
            Ok(match row.named("qty").infer() {
                Value::Int(qty) if qty % 2 == 0 => Acted::Same,
                _ => Acted::Drop,
            })
        }))
    })?;
    timed("group", &|| {
        Ok(Stream::read(&path)
            .select([col("customer"), sum("qty").named("total")])
            .collect()?
            .len())
    })?;
    Ok(())
}

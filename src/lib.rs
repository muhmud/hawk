//! hawk as a library: the formats, streams, stores and server that the `hawk`
//! program runs, for a program in Rust to run them itself.

pub use stream::Stream;

pub mod addresses;
pub mod bits;
pub mod blocks;
pub mod bound;
pub mod chunks;
pub mod column;
pub mod config;
pub mod csv;
pub mod database;
pub mod decimal;
pub mod format;
pub mod grid;
pub mod group;
pub mod http;
pub mod interrupt;
pub mod ints;
pub mod io;
pub mod joined;
pub mod json;
pub mod keyed;
pub mod listen;
pub mod live;
pub mod matching;
pub mod native;
pub mod page;
pub mod pair;
pub mod parquet;
pub mod partial;
pub mod patch;
pub mod path;
pub mod readers;
pub mod record;
pub mod rows;
pub mod scalar;
pub mod schema;
pub mod script;
pub mod server;
pub mod simd;
pub mod sort;
pub mod sql;
pub mod sqlite;
pub mod stage;
pub mod store;
pub mod stream;
pub mod summarize;
pub mod table;
pub mod temporal;
pub mod text;
pub mod toml;
pub mod value;
pub mod window;
pub mod wire;
pub mod xlsx;
pub mod xml;
pub mod xmla;
pub mod yaml;

/// A number of bytes written as digits and a unit: `512M`, `4G`, `100KB`, `1000`.
pub fn size(text: &str) -> Result<usize, String> {
    let upper = text.trim().to_ascii_uppercase();
    let upper = upper.strip_suffix('B').unwrap_or(&upper);
    let (digits, unit) = match upper.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((at, _)) => upper.split_at(at),
        None => (upper, ""),
    };
    let scale: usize = match unit {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => return Err(format!("{text} is not a size; write e.g. 512M or 4G")),
    };
    digits
        .parse::<usize>()
        .ok()
        .and_then(|count| count.checked_mul(scale))
        .ok_or_else(|| format!("{text} is not a size; write e.g. 512M or 4G"))
}

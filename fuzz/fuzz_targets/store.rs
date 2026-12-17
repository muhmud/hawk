//! Any manifest, log records and pages give a store or an error, and never a panic.
//!
//! The input is chunks of `[kind u8][length u16][payload]`, where kind 0 is the
//! manifest, 1 a record of the log and 2 a page of the data file. Each payload is framed
//! with its length and CRC here, as `store::log::frame()` frames it, so that the fuzzer
//! changes what is inside the frames rather than failing their CRCs. `seed` in
//! `fuzz/README.md` makes inputs from a store hawk wrote.

#![no_main]

use std::path::Path;
use std::rc::Rc;

use hawk::schema::{Kind, Schema, Type};
use hawk::store::log::frame;
use hawk::store::{Durability, Store};
use libfuzzer_sys::fuzz_target;

fn schema() -> Rc<Schema> {
    Rc::new(Schema {
        fields: vec![
            ("id".to_string(), Type::new(Kind::Integer)),
            ("v".to_string(), Type::new(Kind::Text)),
        ],
        strict: false,
        checks: Vec::new(),
        key: vec!["id".to_string()],
        indexes: Vec::new(),
        description: None,
    })
}

fn open(directory: &Path) -> anyhow::Result<()> {
    let store = Store::open(Some(directory), Durability::None)?;
    let table = store.table("t", schema())?;
    table.scan(|_, row| {
        let _ = row.len();
        Ok(true)
    })
}

fuzz_target!(|bytes: &[u8]| {
    let (mut manifest, mut log, mut data) = (None, Vec::new(), Vec::new());
    let mut rest = bytes;
    while let [kind, a, b, after @ ..] = rest {
        let length = usize::from(u16::from_le_bytes([*a, *b])).min(after.len());
        let framed = frame(&after[..length]);
        match kind % 3 {
            0 => manifest = Some(framed),
            1 => log.extend_from_slice(&framed),
            _ => data.extend_from_slice(&framed),
        }
        rest = &after[length..];
    }
    let directory = std::env::temp_dir().join(format!("hawk-fuzz-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    if let Some(manifest) = manifest {
        std::fs::write(directory.join("manifest"), manifest).unwrap();
    }
    std::fs::write(directory.join("log"), log).unwrap();
    std::fs::write(directory.join("data.0"), data).unwrap();
    let _ = open(&directory);
});

//! Any manifest, log records and pages give a store or an error, and never a panic.
//!
//! The input is chunks of `[kind u8][length u16][payload]`, where kind 0 is the
//! manifest, 1 a frame of the log's one segment, its header first, 2 a page of the data
//! file and 3 the segment's first LSN, a u64 that names its file, 1 unless given. Each
//! payload but the LSN is framed with its length and CRC here, as
//! `store::log::frame()` frames it, so that the fuzzer changes what is inside the frames
//! rather than failing their CRCs. `seed` in
//! `fuzz/README.md` makes inputs from a store hawk wrote.

#![no_main]

use std::path::Path;
use std::sync::Arc;

use hawk::schema::{Kind, Schema, Type};
use hawk::store::log::frame;
use hawk::store::{Durability, Store};
use libfuzzer_sys::fuzz_target;

fn schema() -> Arc<Schema> {
    Arc::new(Schema {
        fields: vec![
            ("id".to_string(), Type::new(Kind::Integer)),
            ("v".to_string(), Type::new(Kind::Text)),
        ],
        strict: false,
        checks: Vec::new(),
        key: vec!["id".to_string()],
        indexes: Vec::new(),
        description: None,
        partition: None,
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
    let (mut manifest, mut log, mut data, mut first) = (None, Vec::new(), Vec::new(), 1u64);
    let mut rest = bytes;
    while let [kind, a, b, after @ ..] = rest {
        let length = usize::from(u16::from_le_bytes([*a, *b])).min(after.len());
        let payload = &after[..length];
        match kind % 4 {
            0 => manifest = Some(frame(payload)),
            1 => log.extend_from_slice(&frame(payload)),
            2 => data.extend_from_slice(&frame(payload)),
            _ => {
                let mut lsn = [0u8; 8];
                let given = payload.len().min(8);
                lsn[..given].copy_from_slice(&payload[..given]);
                first = u64::from_le_bytes(lsn);
            }
        }
        rest = &after[length..];
    }
    let directory = std::env::temp_dir().join(format!("hawk-fuzz-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    if let Some(manifest) = manifest {
        std::fs::write(directory.join("manifest"), manifest).unwrap();
    }
    std::fs::create_dir_all(directory.join("log")).unwrap();
    std::fs::write(directory.join("log").join(format!("{first:020}.log")), log).unwrap();
    std::fs::write(directory.join("data.0"), data).unwrap();
    let _ = open(&directory);
});

//! Any bytes read as a Parquet file, a spreadsheet or a SQLite database give rows or an
//! error, and never a panic that escapes hawk. The first byte chooses the format.
//!
//! NOTE: hawk catches panics in the `parquet` crate as errors; see `parquet::guarded()`.
//! The default panic hook takes the place of libfuzzer-sys's, which aborts on any panic,
//! so a caught panic passes, and one that escapes still fails, as the target ends in it.

#![no_main]

use hawk::format::Format;
use hawk::stream::Stream;
use libfuzzer_sys::fuzz_target;

const FORMATS: [(Format, &str); 3] = [
    (Format::Parquet, "parquet"),
    (Format::Xlsx, "xlsx"),
    (Format::Sqlite, "db"),
];

fuzz_target!(init: { let _ = std::panic::take_hook(); }, |bytes: &[u8]| {
    let Some((first, rest)) = bytes.split_first() else {
        return;
    };
    let (format, extension) = FORMATS[usize::from(*first) % FORMATS.len()];
    let path = std::env::temp_dir().join(format!("hawk-fuzz-{}.{extension}", std::process::id()));
    std::fs::write(&path, rest).unwrap();
    if let Ok(rows) = Stream::read_as(&path, format).collect() {
        for row in rows {
            let _ = row.text();
        }
    }
});

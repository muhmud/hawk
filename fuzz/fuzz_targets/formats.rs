//! Any bytes read in a text format give rows or an error, and never a panic. The first
//! byte chooses the format.

#![no_main]

use hawk::format::Format;
use hawk::stream::Stream;
use libfuzzer_sys::fuzz_target;

const FORMATS: [Format; 10] = [
    Format::Csv,
    Format::Tsv,
    Format::Json,
    Format::Yaml,
    Format::Toml,
    Format::Xml,
    Format::Logfmt,
    Format::Env,
    Format::Properties,
    Format::Text,
];

fuzz_target!(|bytes: &[u8]| {
    let Some((first, rest)) = bytes.split_first() else {
        return;
    };
    let format = FORMATS[usize::from(*first) % FORMATS.len()];
    if let Ok(rows) = Stream::read_bytes("fuzz", rest, format).collect() {
        for row in rows {
            let _ = row.text();
        }
    }
});

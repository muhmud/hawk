//! Bytes from outside hawk, as an encoded column of a Parquet file holds them, decode
//! to a value or to `None`, and a value they give reads back as itself.

#![no_main]

use hawk::rows::{decoded, encode};
use hawk::scalar::Labels;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let Some(value) = decoded(bytes, &Labels::default()) else {
        return;
    };
    let _ = value.text();
    let (mut labels, mut again) = (Labels::default(), Vec::new());
    encode(&value, &mut again, &mut labels, None);
    let read = decoded(&again, &labels).expect("an encoded value decodes");
    assert_eq!(format!("{read:?}"), format!("{value:?}"));
});

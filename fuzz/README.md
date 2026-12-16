# Fuzzing

Each target feeds hawk bytes that libFuzzer makes and changes, looking for a panic, an
abort or a run that asks for too much memory:

| target    | reads                                                         |
|-----------|---------------------------------------------------------------|
| `decoded` | an encoded value, as a column of a Parquet file hawk wrote has |
| `formats` | CSV, TSV, JSON, YAML, TOML, XML, logfmt, env, properties, text |
| `files`   | a Parquet file, a spreadsheet, a SQLite database               |
| `store`   | a store's manifest, log and data file                          |

`cargo fuzz` needs a nightly compiler, or `RUSTC_BOOTSTRAP=1` with a stable one. From
the repository's root:

    nix develop -c cargo build --release
    cd fuzz
    python3 seed.py ../target/release/hawk
    nix develop .. -c nix-shell -p cargo-fuzz --run \
        'RUSTC_BOOTSTRAP=1 CARGO_BUILD_JOBS=2 cargo fuzz build -O -s none'
    target/x86_64-unknown-linux-gnu/release/store corpus/store -artifact_prefix=artifacts/store/ \
        -max_total_time=600 -rss_limit_mb=2048 -malloc_limit_mb=1024 -max_len=8192 -close_fd_mask=1

`seed.py` puts files hawk reads and writes in `corpus/`, so that fuzzing starts from
inputs that get past magic numbers and checksums. An input that fails is written to
`artifacts/<target>/`; run the target on it alone to see the failure again.

NOTE: building every dependency with instrumentation takes about 4 GB a job. With
little memory free, keep `CARGO_BUILD_JOBS` low, or run under
`systemd-run --user --scope -p MemoryMax=6G` so that only the build is stopped.
`-s none` leaves out AddressSanitizer. It still finds panics, aborts and allocations
past the limits. `-s address` also finds memory errors in `unsafe` code, such as in
`script/row.rs` and the vendored Lua, and takes a good deal more memory to build.

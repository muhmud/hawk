//! Native code against Lua: an expression that hawk works out natively must give what
//! Lua gives for it. Each expression runs as it is, which is native where hawk can
//! make it so, and wrapped in a call of a local function, which keeps it in Lua.
//!
//! Glossary:
//!   table  a CSV file and a Parquet file of the same rows, which `table()` writes once.
//!          `a` and `b` take every pair of `NUMBERS`, the edges of integers, decimals
//!          and floats, as a bug may need two values to meet, e.g. `1.0 * 2.5`
//!   locals the locals of the program that an expression may read, which native code
//!          takes as constants and Lua reads as it goes

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use proptest::prelude::*;

const NUMBERS: &[&str] = &[
    "0",
    "1",
    "-1",
    "7",
    "2.50",
    "-0.10",
    "1e3",
    "2.5E-3",
    "3.",
    "1.0",
    "10",
    "3",
    "-3",
    "0.5",
    "-0.0",
    "0.00",
    "123456789.123456789",
    "36028797018963967",
    "9223372036854775807",
    "-9223372036854775808",
    "0.000000000000000001",
    "1234567890123456789012.5",
];

const TEXTS: &[&str] = &["ann", "Bob", "", "007", "x y", "7", "abc"];

/// The paths of the table; see the glossary.
fn table() -> &'static [PathBuf; 2] {
    static TABLE: OnceLock<[PathBuf; 2]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let directory = std::env::temp_dir().join(format!("hawk-differential-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut csv = String::from("a,b,c,s\n");
        for (row, a) in NUMBERS.iter().enumerate() {
            for (column, b) in NUMBERS.iter().enumerate() {
                let c = NUMBERS[(row * 7 + column) % NUMBERS.len()];
                let text = TEXTS[(row + column) % TEXTS.len()];
                csv += &format!("{a},{b},{c},\"{text}\"\n");
            }
        }
        let paths = [directory.join("t.csv"), directory.join("t.parquet")];
        std::fs::write(&paths[0], csv).unwrap();
        let write = format!("write(\"{}\")", paths[1].display());
        let made = hawk(&write, &paths[0]);
        assert!(made.is_some(), "the Parquet file is written");
        // A program that always fails would agree with any other.
        let read = format!("{LOCALS}return select {{ x = |a + nought + zero + price| }}");
        assert!(hawk(&read, &paths[0]).is_some(), "the locals can be read");
        paths
    })
}

/// What hawk writes for `program` on `input` as JSON, or `None` if it fails.
fn hawk(program: &str, input: &Path) -> Option<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(["-o", "json", program])
        .arg(input)
        .output()
        .unwrap();
    assert!(
        output.status.code().is_some(),
        "{program} was killed: {}",
        output.status
    );
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The first row of output that differs, native first, for a message.
fn first_difference(native: &Option<String>, lua: &Option<String>) -> String {
    let (Some(native), Some(lua)) = (native, lua) else {
        return format!("one failed: native {}, Lua {}", native.is_some(), lua.is_some());
    };
    let differing = native.lines().zip(lua.lines()).enumerate().find(|(_, (a, b))| a != b);
    match differing {
        Some((row, (a, b))) => format!("row {row}: {a} against {b}"),
        None => "one gives more rows".to_string(),
    }
}

fn pick(choices: &[&'static str]) -> impl Strategy<Value = String> {
    prop::sample::select(choices.to_vec()).prop_map(str::to_string)
}

/// The locals; see the glossary. None has the name of a column.
const LOCALS: &str = "local zero, none, half, neg, big, small = 0, -0.0, 0.5, -3, 9223372036854775807, 1e-3; \
                      local nought <const> = 0; local tenth <const> = 0.1; local word <const> = \"ann\"; \
                      local ann, digits = \"ann\", \"7\"; \
                      local price, loss, wide = decimal(\"2.50\"), decimal(\"-0.10\"), int128(7); ";

/// A number: a column, a local or a literal.
fn number() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => pick(&["a", "b", "c"]),
        3 => pick(&["0", "1", "2", "-1", "2.5", "0.1", "1e2", "3", "10", "0.00", "1.0"]),
        2 => pick(&["zero", "none", "half", "neg", "big", "small", "price", "loss", "wide", "nought", "tenth"]),
    ]
}

/// An expression of the columns, mostly of numbers, which divides only by a literal
/// that is not 0, as a run that fails on any row compares nothing.
fn expression() -> impl Strategy<Value = String> {
    number().prop_recursive(3, 12, 2, |inner| {
        prop_oneof![
            6 => (inner.clone(), pick(&["+", "-", "*"]), inner.clone()).prop_map(|(a, op, b)| format!("({a} {op} {b})")),
            2 => (inner.clone(), pick(&["/", "//", "%"]), pick(&["2", "3", "0.5", "2.5", "-4", "1.0", "half", "neg"]))
                .prop_map(|(a, op, b)| format!("({a} {op} {b})")),
            1 => (inner.clone(), pick(&["^"]), pick(&["2", "0.5", "3"])).prop_map(|(a, op, b)| format!("({a} {op} {b})")),
            2 => (inner.clone(), pick(&["==", "~=", "<", "<=", ">", ">="]), inner.clone())
                .prop_map(|(a, op, b)| format!("({a} {op} {b})")),
            1 => (inner.clone(), pick(&["and", "or"]), inner.clone()).prop_map(|(a, op, b)| format!("({a} {op} {b})")),
            1 => (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} .. {b})")),
            1 => (pick(&["s", "\"ann\"", "\"7\"", "\"\"", "ann", "word"]), pick(&["==", "<", "~="]), pick(&["s", "\"Bob\"", "\"007\"", "digits"]))
                .prop_map(|(a, op, b)| format!("({a} {op} {b})")),
            1 => (pick(&["-", "not "]), inner.clone()).prop_map(|(op, a)| format!("{op}({a})")),
            2 => (pick(&["math.abs", "math.floor", "math.ceil", "math.sqrt"]), inner.clone())
                .prop_map(|(function, a)| format!("{function}({a})")),
            1 => (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("math.max({a}, {b})")),
            1 => (inner, pick(&["1", "2", "-1"]), pick(&["1", "3", "-1", "-2"]))
                .prop_map(|(a, from, to)| format!("string.sub({a}, {from}, {to})")),
        ]
    })
}

/// Native code compares dates and the other scalars as Lua does, with a local and with
/// another column, through nulls, for a column that `cast` makes and one of a Parquet
/// file.
#[test]
fn native_code_compares_scalars_as_lua_does() {
    let directory = std::env::temp_dir().join(format!("hawk-scalars-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let csv = directory.join("t.csv");
    std::fs::write(
        &csv,
        "n,day,due,seen,took,id,addr,cost\n\
         1,2024-03-01,2024-03-02,2024-03-01T10:00:00Z,90s,0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b,10.0.0.1,2.50\n\
         2,2024-03-02,2024-03-02,2024-03-01T12:00:00Z,2m,0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c,10.0.0.0/8,2.49\n\
         3,,2024-03-02,,,,,\n\
         4,1969-12-31,,1969-12-31T23:59:59.5Z,1h,ffffffff-c3d4-7e5f-8a9b-0c1d2e3f4a5b,::1,10.00\n",
    )
    .unwrap();
    let cast = "select { \"n\", \"cost\", day = cast(\"day\", date), due = cast(\"due\", date), seen = cast(\"seen\", timestamp), \
                took = cast(\"took\", duration), id = cast(\"id\", uuid), addr = cast(\"addr\", ip) }";
    let parquet = directory.join("t.parquet");
    assert!(hawk(&format!("{cast}:write(\"{}\")", parquet.display()), &csv).is_some());
    let locals = "local d, t, s = date(\"2024-03-02\"), timestamp(\"2024-03-01T12:00:00Z\"), duration(\"2m\"); \
                  local u, a = uuid(\"0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c\"), ip(\"10.0.0.1\"); \
                  local price, none = decimal(\"2.50\"); local id_ = function(v) return v end; ";
    let pairs = [
        ("day", "d"),
        ("day", "due"),
        ("seen", "t"),
        ("took", "s"),
        ("id", "u"),
        ("addr", "a"),
        ("cost", "price"),
        ("day", "none"),
        ("day", "date(\"2024-03-02\")"),
        ("day", "date(\"2024-03-03\") - days(1)"),
        ("day - days(1)", "due"),
        ("day + s", "due - hours(24)"),
        ("seen", "t - hours(2)"),
        ("seen - t", "-s"),
        ("took * 2", "s + minutes(1)"),
        ("took / s", "1"),
        ("seen + day", "t"),
        ("seen", "timestamp \"2024-03-01 12:00:00\""),
        ("cost", "decimal(2.5)"),
        ("n", "int128(2)"),
        ("day", "t"),
        ("day", "true"),
    ];
    let mut compared = 0;
    for (input, start) in [(&csv, cast), (&parquet, "input")] {
        for (a, b) in pairs {
            for op in ["==", "~=", "<", "<=", ">", ">="] {
                for test in [
                    format!("{a} {op} {b}"),
                    format!("{b} {op} {a}"),
                    format!("n > 1 and not ({a} {op} {b})"),
                ] {
                    let native = hawk(&format!("{locals}return {start}:where(|{test}|)"), input);
                    let lua = hawk(&format!("{locals}return {start}:where(|id_({test})|)"), input);
                    assert!(
                        native == lua,
                        "{test} on {}: {}",
                        input.display(),
                        first_difference(&native, &lua)
                    );
                    compared += usize::from(native.is_some());
                }
            }
        }
    }
    assert!(compared > 300, "{compared} tests ran without an error");
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("HAWK_SEEDS").ok().and_then(|cases| cases.parse().ok()).unwrap_or(96),
        ..ProptestConfig::default()
    })]

    /// Native code gives what Lua gives, or both fail.
    #[test]
    fn native_code_gives_what_lua_gives(expression in expression()) {
        for input in table() {
            let shapes = [
                (format!("{LOCALS}return select {{ x = |{expression}| }}"), format!("{LOCALS}local id = function(v) return v end; return select {{ x = |id({expression})| }}")),
                (
                    format!("{LOCALS}return where(|{expression}|):select {{ n = count() }}"),
                    format!("{LOCALS}local id = function(v) return v end; return where(|id({expression})|):select {{ n = count() }}"),
                ),
            ];
            for (native, lua) in shapes {
                let (native, lua) = (hawk(&native, input), hawk(&lua, input));
                prop_assert!(native == lua, "{} on {}: {}", expression, input.display(), first_difference(&native, &lua));
            }
        }
    }
}

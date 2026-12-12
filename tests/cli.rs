//! Runs the `hawk` binary against small text, CSV and JSON inputs.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ORDERS: &str = "id,customer,qty,price\n1,ann,2,5\n2,bob,1,20\n3,\"Smith, J\",4,2.5\n4,ann,,7\n";
const HEADERLESS: &str = "1,ann,2,5\n2,bob,1,20\n";

/// The first document spans two lines, and the third has the key `a.b`.
const NESTED: &str = r#"{"id": 1, "customer": {"name": "ann", "country": "UK"},
 "items": [{"sku": "a", "qty": 2}, {"sku": "b", "qty": 5}], "note": null}
{"id": 2, "customer": {"name": "bob", "country": "FR"}, "items": []}
{"id": 3, "a.b": 7}
"#;

struct Run {
    stdout: String,
    stderr: String,
    success: bool,
}

/// A directory for one test's files, so that tests can run in parallel.
fn dir(test: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn file(dir: &Path, name: &str, content: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_string()
}

fn hawk(args: &[&str], stdin: &str) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A run that fails before it reads its input closes the pipe, which is not an error.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let output = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
        success: output.status.success(),
    }
}

/// Runs a program over `ORDERS` on standard input and returns its output.
fn orders(program: &str) -> String {
    let run = hawk(&["-i", "csv", program], ORDERS);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

fn headerless(program: &str) -> String {
    let run = hawk(&["-i", "csv", "-H", program], HEADERLESS);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

/// Runs hawk over `NESTED` on standard input and returns its output.
fn nested(args: &[&str]) -> String {
    let run = hawk(args, NESTED);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

fn failure(args: &[&str], stdin: &str) -> String {
    let run = hawk(args, stdin);
    assert!(!run.success, "expected a failure, got: {}", run.stdout);
    run.stderr
}

#[test]
fn table_program_selects_columns_by_name() {
    assert_eq!(
        orders(r#"{ "customer", "id" }"#),
        "customer,id\nann,1\nbob,2\n\"Smith, J\",3\nann,4\n"
    );
}

#[test]
fn select_by_position_keeps_the_header_name() {
    assert_eq!(orders("{ 2 }"), "customer\nann\nbob\n\"Smith, J\"\nann\n");
}

#[test]
fn select_renames_and_computes() {
    let program = r#"{ "id", who = "customer", first = 1, total = function(r) return (r.qty or 0) * r.price end }"#;
    assert_eq!(
        orders(program),
        "id,first,total,who\n1,1,10,ann\n2,2,20,bob\n3,3,10,\"Smith, J\"\n4,4,0,ann\n"
    );
}

#[test]
fn one_entry_tables_fix_the_column_order() {
    assert_eq!(
        orders(r#"{ { z = "id" }, { a = "customer" } }"#).lines().next(),
        Some("z,a")
    );
}

#[test]
fn passed_through_fields_are_written_unchanged() {
    let run = hawk(&["-i", "csv", r#"where "code == 7""#], "code,price\n007,1.50\n8,2\n");
    assert_eq!(run.stdout, "code,price\n007,1.50\n");
}

#[test]
fn where_takes_an_expression() {
    assert_eq!(orders(r#"where "qty and qty > 1" { "id" }"#), "id\n1\n3\n");
}

#[test]
fn where_takes_a_function() {
    assert_eq!(
        orders(r#"where(function(r) return r.customer == "ann" end):select { "id" }"#),
        "id\n1\n4\n"
    );
}

#[test]
fn where_alone_passes_whole_rows() {
    assert_eq!(
        orders(r#"where "customer == 'bob'""#),
        "id,customer,qty,price\n2,bob,1,20\n"
    );
}

#[test]
fn where_expression_sees_program_globals_but_fields_win() {
    assert_eq!(orders("limit = 3\nreturn where 'id > limit' { 'id' }"), "id\n4\n");
    assert_eq!(orders("id = 100\nreturn where 'id < 2' { 'id' }"), "id\n1\n");
}

#[test]
fn where_after_select_sees_the_selected_columns() {
    assert_eq!(orders(r#"select { n = "id" }:where "n > 3 and id == nil""#), "n\n4\n");
}

#[test]
fn methods_work_on_input_explicitly() {
    assert_eq!(
        orders(r#"input:where("id == 2"):select { "customer" }"#),
        "customer\nbob\n"
    );
}

#[test]
fn lua_select_is_still_reachable() {
    assert_eq!(
        orders(r##"where(function(r) return r.id == _G.select("#", 1, 2) end) { "id" }"##),
        "id\n2\n"
    );
}

#[test]
fn headerless_input_is_addressed_by_position() {
    assert_eq!(headerless("{ 2 }"), "ann\nbob\n");
    assert_eq!(headerless(r#"where "r[3] > 1" { 1, 4 }"#), "1,5\n");
}

#[test]
fn headerless_columns_can_be_named_in_select() {
    assert_eq!(
        headerless("{ { id = 1 }, { customer = 2 } }"),
        "id,customer\n1,ann\n2,bob\n"
    );
}

#[test]
fn headerless_short_rows_give_empty_fields() {
    let run = hawk(&["-i", "csv", "-H", "{ 1, 3 }"], "a,b,c\nd\n");
    assert_eq!(run.stdout, "a,c\nd,\n");
}

#[test]
fn unknown_column_fails_before_any_output() {
    let run = hawk(&["-i", "csv", r#"{ "id", "custmer" }"#], ORDERS);
    assert!(!run.success);
    assert_eq!(run.stdout, "");
    assert!(run.stderr.contains(r#"no column named "custmer""#), "{}", run.stderr);
    assert!(run.stderr.contains("id, customer, qty, price"), "{}", run.stderr);
}

#[test]
fn position_past_the_header_fails() {
    assert!(failure(&["-i", "csv", "{ 9 }"], ORDERS).contains("no column 9"));
}

#[test]
fn names_fail_without_a_header() {
    assert!(failure(&["-i", "csv", "-H", r#"{ "customer" }"#], HEADERLESS).contains("the input has no header"));
}

#[test]
fn bad_where_expression_fails() {
    assert!(failure(&["-i", "csv", r#"where "qty >""#], ORDERS).contains("syntax error"));
}

#[test]
fn retained_row_cannot_be_read_later() {
    let program = "where(function(r) kept = r return true end):where(function(r) return kept.id end)";
    assert!(
        failure(&["-i", "csv", program], ORDERS).contains("a row can only be used during the call that received it")
    );
}

#[test]
fn program_must_return_a_stream_or_table() {
    assert!(failure(&["-i", "csv", "42"], ORDERS).contains("got integer"));
}

#[test]
fn unwritten_stream_warns() {
    let run = hawk(&["-i", "csv", r#"local s = where "id""#], ORDERS);
    assert!(run.success);
    assert_eq!(run.stdout, "");
    assert!(
        run.stderr.contains("did not return it or call write()"),
        "{}",
        run.stderr
    );
}

#[test]
fn script_file_with_sources_and_outputs() {
    let dir = dir("script_file");
    let orders = file(&dir, "orders.csv", ORDERS);
    let big = dir.join("big.csv");
    let script = file(
        &dir,
        "report.lua",
        &format!(
            "#!/usr/bin/env hawk -f\n\
             local orders = source({orders:?})\n\
             local big = orders:where('qty and qty > 1')\n\
             big:write({:?})\n\
             big:select {{ 'customer', double = function(r) return r.qty * 2 end }}:write()\n",
            big.to_str().unwrap()
        ),
    );
    let run = hawk(&["-f", &script], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "customer,double\nann,4\n\"Smith, J\",8\n");
    assert_eq!(
        fs::read_to_string(big).unwrap(),
        "id,customer,qty,price\n1,ann,2,5\n3,\"Smith, J\",4,2.5\n"
    );
}

#[test]
fn script_error_reports_the_file_line() {
    let dir = dir("script_error");
    let script = file(&dir, "bad.lua", "#!/usr/bin/env hawk -f\n\nerror('boom')\n");
    let stderr = failure(&["-f", &script], "");
    assert!(stderr.contains("bad.lua:3: boom"), "{stderr}");
}

#[test]
fn source_options_name_headerless_columns() {
    let dir = dir("source_options");
    let path = file(&dir, "nh.csv", HEADERLESS);
    let program = format!("source({path:?}, {{ header = false, columns = {{ 'id', 'customer' }} }}) {{ 'customer' }}");
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "customer\nann\nbob\n");
    let program = format!("source({path:?}, {{ headers = false }})");
    assert!(failure(&[&program], "").contains(r#"unknown option "headers""#));
}

#[test]
fn several_input_files_are_one_stream() {
    let dir = dir("several_files");
    let a = file(&dir, "a.csv", "id,n\n1,x\n");
    let b = file(&dir, "b.csv", "id,n\n2,y\n");
    let c = file(&dir, "c.csv", "id,m\n3,z\n");
    let run = hawk(&["{ 'id' }", &a, &b], "");
    assert_eq!(run.stdout, "id\n1\n2\n");
    assert!(failure(&["{ 'id' }", &a, &c], "").contains("different header row"));
}

#[test]
fn missing_input_file_fails() {
    assert!(failure(&["input", "/nonexistent/hawk.csv"], "").contains("cannot open /nonexistent/hawk.csv"));
}

#[test]
fn where_on_an_empty_field_is_false() {
    assert_eq!(orders(r#"where "qty > 1" { "id" }"#), "id\n1\n3\n");
    assert_eq!(orders(r#"where "qty <= 1" { "id" }"#), "id\n2\n");
}

#[test]
fn json_rows_pass_through_unchanged() {
    assert_eq!(
        nested(&[r#"where "id ~= 2""#]),
        concat!(
            r#"{"id":1,"customer":{"name":"ann","country":"UK"},"#,
            r#""items":[{"sku":"a","qty":2},{"sku":"b","qty":5}],"note":null}"#,
            "\n",
            r#"{"id":3,"a.b":7}"#,
            "\n"
        )
    );
}

#[test]
fn where_reads_nested_values() {
    let ids = |condition: &str| nested(&[&format!("where({condition:?}) {{ \"id\" }}")]);
    assert_eq!(ids("customer.country == 'UK'"), "{\"id\":1}\n");
    assert_eq!(ids("items[2].qty > 4"), "{\"id\":1}\n");
    assert_eq!(ids("items and #items == 0"), "{\"id\":2}\n");
    assert_eq!(ids("r['a.b'] == 7"), "{\"id\":3}\n");
    assert_eq!(ids("not customer"), "{\"id\":3}\n");
}

#[test]
fn where_function_reads_nested_values() {
    let program = r#"where(function(r) return r.customer.name == "bob" end) { "id" }"#;
    assert_eq!(nested(&[program]), "{\"id\":2}\n");
}

#[test]
fn select_follows_paths() {
    assert_eq!(
        nested(&[r#"{ "id", "customer.country", last = "items[-1].sku", "a.b" }"#]),
        concat!(
            r#"{"id":1,"country":"UK","b":null,"last":"b"}"#,
            "\n",
            r#"{"id":2,"country":"FR","b":null,"last":null}"#,
            "\n",
            r#"{"id":3,"country":null,"b":7,"last":null}"#,
            "\n"
        )
    );
}

#[test]
fn bad_path_fails() {
    assert!(failure(&[r#"{ "items[0]" }"#], NESTED).contains("positions start at 1"));
}

#[test]
fn computed_column_may_return_a_table() {
    let program = "where 'id == 1' { list = function(r) return { r.id, 'x' } end, \
                   object = function(r) return { n = #r.items, country = r.customer.country } end }";
    assert_eq!(
        nested(&[program]),
        "{\"list\":[1,\"x\"],\"object\":{\"country\":\"UK\",\"n\":2}}\n"
    );
}

#[test]
fn json_to_csv() {
    assert_eq!(
        nested(&["-o", "csv", r#"{ "id", "customer.name", "items" }"#]),
        concat!(
            "id,name,items\n",
            "1,ann,\"[{\"\"sku\"\":\"\"a\"\",\"\"qty\"\":2},{\"\"sku\"\":\"\"b\"\",\"\"qty\"\":5}]\"\n",
            "2,bob,[]\n",
            "3,,\n"
        )
    );
}

#[test]
fn json_to_csv_takes_columns_from_the_first_row() {
    let run = hawk(&["-o", "csv", "where 'true'"], "{\"a\":1,\"b\":2}\n{\"b\":3}\n");
    assert_eq!(run.stdout, "a,b\n1,2\n,3\n");
}

#[test]
fn json_to_csv_fails_on_a_column_the_header_lacks() {
    let run = hawk(&["-o", "csv", "where 'true'"], "{\"a\":1}\n{\"a\":2,\"c\":4}\n");
    assert!(!run.success);
    assert_eq!(run.stdout, "a\n1\n");
    assert!(run.stderr.contains("a row has the column \"c\""), "{}", run.stderr);
}

#[test]
fn csv_to_json() {
    assert_eq!(
        orders(r#"write(nil, { format = "json" })"#),
        concat!(
            "{\"id\":1,\"customer\":\"ann\",\"qty\":2,\"price\":5}\n",
            "{\"id\":2,\"customer\":\"bob\",\"qty\":1,\"price\":20}\n",
            "{\"id\":3,\"customer\":\"Smith, J\",\"qty\":4,\"price\":2.5}\n",
            "{\"id\":4,\"customer\":\"ann\",\"qty\":null,\"price\":7}\n"
        )
    );
    assert_eq!(
        hawk(&["-i", "csv", "-H", "-o", "json", "{ 2 }"], HEADERLESS).stdout,
        "[\"ann\"]\n[\"bob\"]\n"
    );
}

#[test]
fn format_follows_the_file_extension() {
    let dir = dir("extension");
    let input = file(&dir, "in.jsonl", "{\"a\":1}\n");
    let csv = dir.join("out.csv");
    let json = dir.join("out.json");
    let program = format!("write({csv:?}) write({json:?}) write()");
    let run = hawk(&[&program, &input], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "{\"a\":1}\n");
    assert_eq!(fs::read_to_string(csv).unwrap(), "a\n1\n");
    assert_eq!(fs::read_to_string(json).unwrap(), "{\"a\":1}\n");
}

#[test]
fn top_level_array_is_read_as_rows() {
    let run = hawk(
        &["where 'true'"],
        "[{\"a\":1},\n {\"a\":2}]\n[3,\"x\"]\n[[1,2],[3]]\n[]",
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "{\"a\":1}\n{\"a\":2}\n[3,\"x\"]\n[1,2]\n[3]\n");
}

#[test]
fn array_rows_are_read_by_position() {
    let run = hawk(&["where 'r[2] == [[x]]' { 1 }"], "[3,\"x\"]\n[4,\"y\"]\n");
    assert_eq!(run.stdout, "[3]\n");
}

#[test]
fn rows_option_finds_nested_rows() {
    let dir = dir("rows");
    let input = file(
        &dir,
        "doc.json",
        r#"{"meta": {"orders": 1}, "data": {"orders": [{"id": 1}, {"id": 2}]}, "more": [9]}"#,
    );
    let run = hawk(&[&format!("source({input:?}, {{ rows = 'data.orders' }}):write()")], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "{\"id\":1}\n{\"id\":2}\n");
}

#[test]
fn input_format_can_be_forced() {
    let run = hawk(&["-i", "csv", "-H", "{ 1 }"], "[x\n");
    assert_eq!(run.stdout, "[x\n");
    let run = hawk(&["-i", "json", "{ 'a' }"], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "");
}

#[test]
fn truncated_json_fails() {
    let run = hawk(&["{ 'a' }"], "{\"a\":1}\n{\"a\":");
    assert!(!run.success);
    assert_eq!(run.stdout, "{\"a\":1}\n");
    assert!(run.stderr.contains("line 2"), "{}", run.stderr);
}

#[test]
fn scalar_row_fails() {
    assert!(failure(&["{ 'a' }"], "{\"a\":1} 5").contains("expected an object or an array"));
    assert!(failure(&["{ 'a' }"], "[{\"a\":1}, 5]").contains("a row must be an object or an array"));
}

#[test]
fn unknown_format_fails() {
    assert!(failure(&["-i", "csv", "write(nil, { format = 'xml' })"], ORDERS).contains("unknown format \"xml\""));
}

#[test]
fn match_gives_each_row_to_the_first_rule_it_passes() {
    let size = |name: &str| format!("{{ \"id\", size = function() return {name:?} end }}");
    let program = format!(
        "match \"qty > 3\" {} \"qty > 1\" {} {}",
        size("big"),
        size("mid"),
        size("small")
    );
    assert_eq!(orders(&program), "id,size\n1,mid\n2,small\n3,big\n4,small\n");
}

#[test]
fn match_drops_rows_that_no_rule_takes() {
    assert_eq!(
        orders(r#"match "qty > 3" { "id" } "price > 6" { "id" }"#),
        "id\n2\n3\n4\n"
    );
}

#[test]
fn match_condition_without_columns_passes_the_row_on() {
    assert_eq!(
        orders(r#"match "qty > 3" "customer == [[bob]]""#),
        "id,customer,qty,price\n2,bob,1,20\n3,\"Smith, J\",4,2.5\n"
    );
}

#[test]
fn match_rules_with_different_columns_give_all_of_them() {
    let program = r#"match "qty > 3" { "id", "qty" } "price > 6" { "id", "price" }"#;
    assert_eq!(orders(program), "id,qty,price\n2,,20\n3,4,\n4,,7\n");
}

#[test]
fn match_on_json_keeps_each_rule_its_own_shape() {
    let run = hawk(
        &[r#"match "a > 2" { "a" } "b > 1""#],
        "{\"a\":1,\"b\":2}\n{\"a\":5,\"b\":3}\n",
    );
    assert_eq!(run.stdout, "{\"a\":1,\"b\":2}\n{\"a\":5}\n");
}

#[test]
fn match_is_a_stream() {
    let program = r#"input:match(function(r) return r.id < 3 end) { "id", "qty" }:where("qty > 1"):write()"#;
    assert_eq!(orders(program), "id,qty\n1,2\n");
}

#[test]
fn match_ends_at_the_rule_without_a_condition() {
    let error = failure(&["-i", "csv", r#"match "id == 1" { "id" } { "id" } "id == 2""#], ORDERS);
    assert!(error.contains("expected a table of columns"), "{error}");
}

#[test]
fn match_needs_a_function_or_a_string() {
    assert!(failure(&["-i", "csv", "match(5)"], ORDERS).contains("match: expected a function or a string"));
}

#[test]
fn match_action_returns_the_row_to_pass_on() {
    let program = "match 'qty > 1' (function(r) return { id = r.id, total = r.qty * r.price } end)";
    assert_eq!(orders(program), "id,total\n1,10\n3,10\n");
}

#[test]
fn match_action_may_drop_or_keep_the_row() {
    let program = "match 'id < 4' (function(r) if r.id ~= 2 then return r end end) { 'id' }";
    assert_eq!(
        hawk(&["-i", "csv", "-o", "json", program], ORDERS).stdout,
        concat!(
            "{\"id\":1,\"customer\":\"ann\",\"qty\":2,\"price\":5}\n",
            "{\"id\":3,\"customer\":\"Smith, J\",\"qty\":4,\"price\":2.5}\n",
            "{\"id\":4}\n"
        )
    );
}

#[test]
fn match_action_can_keep_state() {
    let program = "local n = 0\n\
                   match(function(r) return r.customer == 'ann' end)(function(r) n = n + 1 return { id = r.id, n = n } end):write()";
    assert_eq!(orders(program), "id,n\n1,1\n4,2\n");
}

#[test]
fn match_action_must_return_a_row() {
    assert!(
        failure(&["-i", "csv", "match 'true' (function(r) return 5 end)"], ORDERS)
            .contains("expected the action to return")
    );
}

#[test]
fn expect_orders_the_columns() {
    assert_eq!(
        orders(r#"where "id == 1":expect { "price", "id", "qty", "customer" }"#),
        "price,id,qty,customer\n5,1,2,ann\n"
    );
}

#[test]
fn expect_fails_on_missing_and_extra_columns_before_any_output() {
    let run = hawk(
        &["-i", "csv", r#"expect { "id", "customer", "qty", "price", "total" }"#],
        ORDERS,
    );
    assert_eq!(run.stdout, "");
    assert!(run.stderr.contains("no column \"total\""), "{}", run.stderr);
    let run = hawk(&["-i", "csv", r#"expect { "id", "price" }"#], ORDERS);
    assert_eq!(run.stdout, "");
    assert!(run.stderr.contains("unexpected column \"customer\""), "{}", run.stderr);
}

#[test]
fn expect_checks_each_match_rule_before_any_output() {
    let program = r#"match "qty > 3" { "id", "qty" } "price > 6" { "id", "price" }:expect { "id", "qty", "price" }"#;
    let run = hawk(&["-i", "csv", program], ORDERS);
    assert_eq!(run.stdout, "");
    assert!(
        run.stderr
            .contains("no column \"price\" in a row with the columns id, qty"),
        "{}",
        run.stderr
    );
}

#[test]
fn expect_sets_the_columns_of_match_actions() {
    let program = "match 'qty > 1' (function(r) return { total = r.qty * r.price, id = r.id } end) \
                   { 'id', total = 'price' }:expect { 'total', 'id' }";
    assert_eq!(orders(program), "total,id\n10,1\n20,2\n10,3\n7,4\n");
}

#[test]
fn expect_checks_json_rows() {
    let input = "{\"a\":1,\"b\":null}\n{\"b\":3,\"a\":4}\n{\"a\":5}\n";
    let run = hawk(&["expect { 'b', 'a' }"], input);
    assert!(!run.success);
    assert_eq!(run.stdout, "{\"b\":null,\"a\":1}\n{\"b\":3,\"a\":4}\n");
    assert!(run.stderr.contains("row 3: no column \"b\""), "{}", run.stderr);
    assert!(failure(&["expect { 'a' }"], "{\"a\":1,\"c\":2}\n").contains("row 1: unexpected column \"c\""));
}

#[test]
fn expect_names_rows_that_have_no_names() {
    let run = hawk(&["-i", "csv", "-H", "-o", "json", "expect { 'x', 'y' }"], "1,2\n3\n");
    assert_eq!(run.stdout, "{\"x\":1,\"y\":2}\n");
    assert!(run.stderr.contains("row 2: 1 fields, expected 2"), "{}", run.stderr);
}

#[test]
fn expect_needs_a_list_of_distinct_names() {
    for program in [
        "expect {}",
        "expect { 'id', 'id' }",
        "expect { id = 'x' }",
        "expect { 1 }",
    ] {
        assert!(
            failure(&["-i", "csv", program], ORDERS).contains("expected a list of column names"),
            "{program}"
        );
    }
}

/// Process listing in the style of `ps`, with a header row and uneven spacing.
const PROCESSES: &str = "USER   PID  CPU COMMAND\nroot     1  0.0 init\nann    204 12.5 hawk\n\nbob     77  3.0 vi\n";

/// Runs hawk over `PROCESSES` on standard input and returns its output.
fn processes(args: &[&str]) -> String {
    let run = hawk(args, PROCESSES);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

#[test]
fn text_is_the_format_of_unrecognised_input() {
    assert_eq!(processes(&["{ 4, 2 }"]), "COMMAND PID\ninit 1\nhawk 204\n \nvi 77\n");
}

#[test]
fn text_rows_that_are_not_changed_keep_their_spacing() {
    let run = hawk(
        &[r#"where "r[3] > 1""#],
        "root     1  0.0 init\n  ann  204 12.5\thawk\n",
    );
    assert_eq!(run.stdout, "  ann  204 12.5\thawk\n");
    assert_eq!(
        processes(&["--header", r#"where "PID == 204""#]),
        "USER PID CPU COMMAND\nann    204 12.5 hawk\n"
    );
}

#[test]
fn text_header_names_the_columns() {
    assert_eq!(
        processes(&["--header", r#"where "CPU > 1" { "COMMAND", "PID" }"#]),
        "COMMAND PID\nhawk 204\nvi 77\n"
    );
    assert!(failure(&[r#"{ "PID" }"#], PROCESSES).contains("the input has no header"));
}

#[test]
fn position_zero_is_the_whole_line() {
    assert_eq!(
        processes(&["-o", "json", r#"where "r[2] == 77" { line = 0, user = 1 }"#]),
        "{\"line\":\"bob     77  3.0 vi\",\"user\":\"bob\"}\n"
    );
    assert_eq!(processes(&[r#"where "r[0]:find('vi$')" { 1 }"#]), "bob\n");
}

#[test]
fn position_zero_needs_an_unchanged_text_row() {
    assert!(failure(&["select { 1 } { 0 }"], PROCESSES).contains("0 is the whole line"));
    assert!(failure(&["-i", "csv", "{ 0 }"], ORDERS).contains("0 is the whole line"));
}

#[test]
fn separator_divides_text_fields() {
    let passwd = "root:x:0:0::/root:/bin/sh\nann:x:1000:100:Ann Lee:/home/ann:/bin/zsh\n";
    assert_eq!(
        hawk(&["-F", ":", "{ 1, 5, 7 }"], passwd).stdout,
        "root  /bin/sh\nann Ann Lee /bin/zsh\n"
    );
    assert_eq!(
        hawk(&["-F", ":", "-o", "csv", r#"where "r[5] == nil" { 1, 5 }"#], passwd).stdout,
        "root,\n"
    );
    assert!(failure(&["-F", "", "{ 1 }"], passwd).contains("separator cannot be empty"));
    assert!(failure(&["-i", "csv", "-F", ":", "{ 1 }"], passwd).contains("applies to text only"));
}

#[test]
fn source_options_set_the_separator_and_header() {
    let dir = dir("source_options_set_the_separator_and_header");
    let path = file(&dir, "users", "name:shell\nann:zsh\nbob:sh\n");
    let program = format!("source({path:?}, {{ separator = ':', header = true }}) {{ 'shell' }}");
    assert_eq!(hawk(&[&program], "").stdout, "shell\nzsh\nsh\n");
    let program = format!("source({path:?}, {{ separator = ':', columns = {{ 'name', 'shell' }} }}) {{ 'name' }}");
    assert_eq!(hawk(&[&program], "").stdout, "name\nname\nann\nbob\n");
}

#[test]
fn text_converts_to_and_from_other_formats() {
    assert_eq!(
        processes(&["--header", "-o", "csv", r#"where "PID > 1" { "USER", "CPU" }"#]),
        "USER,CPU\nann,12.5\nbob,3.0\n"
    );
    assert_eq!(
        processes(&["--header", "-o", "json", r#"where "USER == [[ann]]""#]),
        "{\"USER\":\"ann\",\"PID\":204,\"CPU\":12.5,\"COMMAND\":\"hawk\"}\n"
    );
    assert_eq!(
        nested(&["-o", "text", r#"{ "id", "customer.name" }"#]),
        "id name\n1 ann\n2 bob\n3 \n"
    );
    assert_eq!(orders_as_text(), "id qty\n1 2\n2 1\n3 4\n4 \n");
}

fn orders_as_text() -> String {
    let dir = dir("orders_as_text");
    let out = dir.join("out.txt");
    let program = format!("select {{ 'id', 'qty' }}:write({:?})", out.to_str().unwrap());
    let run = hawk(&["-i", "csv", &program], ORDERS);
    assert!(run.success, "{}", run.stderr);
    fs::read_to_string(out).unwrap()
}

#[test]
fn text_lines_may_end_with_a_carriage_return_or_nothing() {
    assert_eq!(hawk(&["{ 2 }"], "a b\r\nc d").stdout, "b\nd\n");
}

#[test]
fn header_flags_cannot_be_combined() {
    assert!(failure(&["--header", "-H", "{ 1 }"], "").contains("cannot be used with"));
}

#[test]
fn text_that_starts_like_json_is_still_text() {
    assert_eq!(
        hawk(&["{ 2 }"], "[12:00] started\n[12:01] stopped\n").stdout,
        "started\nstopped\n"
    );
    assert_eq!(hawk(&["{ 1 }"], "{a} b\n").stdout, "{a}\n");
    assert_eq!(
        hawk(&["{ 2 }"], "[1, \"x\"]\n[2, \"y\"]\n").stdout,
        "[\"x\"]\n[\"y\"]\n"
    );
}

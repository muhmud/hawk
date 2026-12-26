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
    /// The exit status, if the run ended with one.
    code: Option<i32>,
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
    hawk_bytes(args, stdin.as_bytes())
}

fn hawk_bytes(args: &[&str], stdin: &[u8]) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A run that fails before it reads its input closes the pipe, which is not an error.
    let _ = child.stdin.take().unwrap().write_all(stdin);
    let output = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
        success: output.status.success(),
        code: output.status.code(),
    }
}

/// Runs a program over `ORDERS` on standard input and returns its output.
fn orders(program: &str) -> String {
    let run = hawk(&["-i", "csv", program], ORDERS);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

fn headerless(program: &str) -> String {
    let run = hawk(&["-i", "csv", "--no-header", program], HEADERLESS);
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
        "id,who,first,total\n1,ann,1,10\n2,bob,2,20\n3,\"Smith, J\",3,10.0\n4,ann,4,0\n"
    );
}

#[test]
fn select_keeps_the_order_written() {
    assert_eq!(
        orders(r#"{ z = "id", "qty", a = "customer" }"#).lines().next(),
        Some("z,qty,a")
    );
}

#[test]
fn passed_through_fields_are_written_unchanged() {
    let run = hawk(&["-i", "csv", r#"where "price < 2""#], "code,price\n007,1.50\n8,2\n");
    assert_eq!(run.stdout, "code,price\n007,1.50\n");
}

#[test]
fn zero_padded_digits_are_text() {
    let run = hawk(
        &["-i", "csv", "-o", "json", "where |code == '007' or code == 8|"],
        "code,n\n007,-01\n8,0.5\n7,0\n",
    );
    assert_eq!(
        run.stdout, "{\"code\":\"007\",\"n\":\"-01\"}\n{\"code\":8,\"n\":0.5}\n",
        "{}",
        run.stderr
    );
}

#[test]
fn text_ordered_against_a_number_is_false() {
    let run = hawk(&["where 'r[2] > 5'"], "a 10\nb n/a\nc 7\n");
    assert_eq!(run.stdout, "a 10\nc 7\n", "{}", run.stderr);
    let run = hawk(&["where |r => r[2] <= 5 or 5 <= r[2]|"], "a 10\nb n/a\n");
    assert_eq!(run.stdout, "a 10\n", "{}", run.stderr);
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
    assert_eq!(headerless("{ id = 1, customer = 2 }"), "id,customer\n1,ann\n2,bob\n");
}

#[test]
fn headerless_short_rows_give_empty_fields() {
    let run = hawk(&["-i", "csv", "--no-header", "{ 1, 3 }"], "a,b,c\nd\n");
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
    assert!(failure(&["-i", "csv", "--no-header", r#"{ "customer" }"#], HEADERLESS).contains("the input has no header"));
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
        nested(&[r#"{ "id", "customer.country", last = "items[-1].sku", "a.b" }"#]), "{\"id\":1,\"country\":\"UK\",\"last\":\"b\",\"b\":null}\n{\"id\":2,\"country\":\"FR\",\"last\":null,\"b\":null}\n{\"id\":3,\"country\":null,\"last\":null,\"b\":7}\n");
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
        "{\"list\":[1,\"x\"],\"object\":{\"n\":2,\"country\":\"UK\"}}\n"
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
        hawk(&["-i", "csv", "--no-header", "-o", "json", "{ 2 }"], HEADERLESS).stdout,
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
    let run = hawk(&["-i", "csv", "--no-header", "{ 1 }"], "[x\n");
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
fn a_plain_value_is_a_row_of_one_field() {
    let run = hawk(&["-i", "json", "where |r => true|"], "3 \"x\" [1,2] {\"a\":1} null");
    assert_eq!(run.stdout, "[3]\n[\"x\"]\n[1,2]\n{\"a\":1}\n[null]\n", "{}", run.stderr);
    let run = hawk(&["-i", "json", "{ total = sum(1) }"], "3\n4\n");
    assert_eq!(run.stdout, "{\"total\":7}\n", "{}", run.stderr);
}

#[test]
fn unknown_format_fails() {
    assert!(failure(&["-i", "csv", "write(nil, { format = 'avro' })"], ORDERS).contains("unknown format \"avro\""));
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
    assert_eq!(orders(program), "id,total\n1,10\n3,10.0\n");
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
fn a_schema_converts_rows_and_fails_with_every_problem() {
    let program = r#"
        local order = schema {
          id = types.integer, customer = types.text { max = 3 }, qty = types.integer { min = 2 },
          price = types.decimal, note = types.optional(types.text),
        }
        return input:schema(order):select { "id", "price", kind = |type(qty)| }
    "#;
    let run = hawk(
        &["-i", "csv", program],
        "id,customer,qty,price\n1,ann,2,5\n2,bob,3,1.50\n",
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "id,price,kind\n1,5,number\n2,1.50,number\n");
    let run = hawk(&["-i", "csv", program], ORDERS);
    assert!(!run.success);
    assert!(
        run.stderr
            .contains("the rows do not fit the schema: row 2: qty: is below 2"),
        "{}",
        run.stderr
    );
    let run = hawk(&["-i", "csv", "input:schema(schema { id = types.integer })"], ORDERS);
    assert!(run.stderr.contains("customer: is not in the schema"), "{}", run.stderr);
    let run = hawk(&["return types.intger"], "");
    assert!(run.stderr.contains("types has no \"intger\""), "{}", run.stderr);
    let run = hawk(&["return types.date { min = 1 }"], "");
    assert!(run.stderr.contains("types.date: takes no min"), "{}", run.stderr);
}

#[test]
fn a_schema_fills_defaults_computes_fields_and_runs_checks() {
    let program = r#"
        local booking = schema({
          id     = types.integer { serial = true },
          status = types.enum { "new", "paid" } { default = "new" },
          qty    = types.integer { check = |v => v % 2 == 0| },
          price  = types.decimal { places = 2 },
          starts = types.date,
          ends   = types.date { check = { after_start = |v, row => v >= row.starts| } },
          total  = types.decimal { generated = |qty * price|, places = 2 },
          made   = types.text { default = function() return "today" end },
        }, { check = { small = |qty <= 10| }, key = "id" })
        print(booking)
        for _, t in ipairs {
          { qty = 2, price = "1.005", starts = "2026-01-01", ends = "2026-01-02" },
          { qty = 4, price = "3", starts = "2026-01-01", ends = "2026-01-03", status = "paid" },
          { qty = 3, price = 1, starts = "2026-01-05", ends = "2026-01-02" },
          { qty = 12, price = 1, starts = "2026-01-01", ends = "2026-01-02" },
          { qty = 2, price = 1, starts = "2026-01-01", ends = "2026-01-02", total = 5, status = null },
        } do
          local row, problems = booking:check(t)
          if row then print(row.id, row.status, row.price, row.total, row.made)
          else for _, p in ipairs(problems) do print(p.field, p.message) end end
        end
    "#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "schema({ id = integer { serial = true }, status = enum { \"new\", \"paid\" } { default = \"new\" }, \
         qty = integer { check = { function } }, price = decimal { places = 2 }, starts = date, \
         ends = date { check = { after_start = function } }, total = decimal { places = 2, generated = function }, \
         made = text { default = function } }, { key = { \"id\" }, check = { small = function } })\n\
         1\tnew\t1.01\t2.02\ttoday\n\
         2\tpaid\t3.00\t12.00\ttoday\n\
         qty\tfails its check\n\
         ends\tfails check after_start\n\
         \tfails check small\n\
         status\tis required\n\
         total\tis generated, so a row cannot give it\n"
    );
    let run = hawk(&["types.text { places = 2 }"], "");
    assert!(run.stderr.contains("types.text: takes no places"), "{}", run.stderr);
    let run = hawk(&["types.integer { default = \"x\" }"], "");
    assert!(
        run.stderr.contains("types.integer: default: \"x\" is not an integer"),
        "{}",
        run.stderr
    );
    let run = hawk(&["schema({ a = types.text }, { key = \"b\" })"], "");
    assert!(
        run.stderr.contains("schema: the key \"b\" is not a field"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_schema_checks_a_value_and_converts_it_unless_strict() {
    let program = r#"
        local s = schema { qty = types.integer, at = types.date, tags = types.list(types.text) { max = 1 } }
        local row = s:check { qty = "5", at = "2026-01-02", tags = { "a" } }
        print(row.qty + 1, row.at, s)
        local _, problems = s:check { qty = 1.5, tags = { "a", "b" }, extra = 1 }
        for _, problem in ipairs(problems) do print(problem.field, problem.message) end
        local _, problems = schema({ qty = types.integer }, { strict = true }):check { qty = "5" }
        print(problems[1].message)
    "#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "6\t2026-01-02\tschema { qty = integer, at = date, tags = list(text) { max = 1 } }\n\
         extra\tis not in the schema\n\
         qty\t1.5 is not an integer\n\
         at\tis required\n\
         tags\thas more than 1 items\n\
         \"5\" is not an integer\n"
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
    assert_eq!(orders(program), "total,id\n10,1\n20,2\n10.0,3\n7,4\n");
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
    let run = hawk(
        &["-i", "csv", "--no-header", "-o", "json", "expect { 'x', 'y' }"],
        "1,2\n3\n",
    );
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
fn position_zero_is_the_row_as_a_value_when_it_is_not_a_line() {
    assert_eq!(
        hawk(&["-o", "json", "select { 2, 1 } { row = 0 }"], "a b\n").stdout,
        "{\"row\":[\"b\",\"a\"]}\n"
    );
    assert_eq!(
        hawk(&["-i", "csv", "-o", "json", "where 'id == 2' { row = 0 }"], ORDERS).stdout,
        "{\"row\":{\"id\":2,\"customer\":\"bob\",\"qty\":1,\"price\":20}}\n"
    );
    assert_eq!(
        nested(&["where 'id == 3' { doc = 0 }"]),
        "{\"doc\":{\"id\":3,\"a.b\":7}}\n"
    );
}

#[test]
fn separator_divides_text_fields() {
    let passwd = "root:x:0:0::/root:/bin/sh\nann:x:1000:100:Ann Lee:/home/ann:/bin/zsh\n";
    assert_eq!(
        hawk(&["-F", ":", "{ 1, 5, 7 }"], passwd).stdout,
        "root::/bin/sh\nann:Ann Lee:/bin/zsh\n"
    );
    assert_eq!(
        hawk(&["-F", ":", "-o", "csv", r#"where "r[5] == nil" { 1, 5 }"#], passwd).stdout,
        "root,\n"
    );
    assert!(failure(&["-F", "", "{ 1 }"], passwd).contains("separator cannot be empty"));
    assert!(failure(&["-i", "json", "-F", ":", "{ 1 }"], passwd).contains("applies to CSV, TSV and text only"));
}

#[test]
fn source_options_set_the_separator_and_header() {
    let dir = dir("source_options_set_the_separator_and_header");
    let path = file(&dir, "users", "name:shell\nann:zsh\nbob:sh\n");
    let program = format!("source({path:?}, {{ separator = ':', header = true }}) {{ 'shell' }}");
    assert_eq!(hawk(&[&program], "").stdout, "shell\nzsh\nsh\n");
    let program = format!("source({path:?}, {{ separator = ':', columns = {{ 'name', 'shell' }} }}) {{ 'name' }}");
    assert_eq!(hawk(&[&program], "").stdout, "name\nann\nbob\n");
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
        "1 ann\n2 bob\n3 \n"
    );
    assert_eq!(orders_as_text(), "1 2\n2 1\n3 4\n4 \n");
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
    assert!(failure(&["-H", "--no-header", "{ 1 }"], "").contains("cannot be used with"));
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

const LOG: &str = "ann 2 x\nbob 5 y\nEND\ncat 3 z\n";

/// Runs a program over `LOG` on standard input and returns its output.
fn log(program: &str) -> String {
    let run = hawk(&[program], LOG);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

#[test]
fn rows_have_a_length_and_count_from_the_end() {
    assert_eq!(log(r#"where '#r == 3' { -1, 1 }"#), "x ann\ny bob\nz cat\n");
    assert_eq!(
        log(r#"where "r[-1] == 'y'" { last = function(r) return r[-2] end }"#),
        "5\n"
    );
    assert_eq!(log("where '#r == 1' { -3 }"), "\n");
    assert_eq!(orders(r#"where "id == 1" { -1, -4 }"#), "price,id\n5,1\n");
    assert!(failure(&["-i", "csv", "{ -5 }"], ORDERS).contains("no column -5"));
}

#[test]
fn at_describes_the_row_being_processed() {
    let dir = dir("at_describes_the_row_being_processed");
    let a = file(&dir, "a.txt", "x\ny\n");
    let b = file(&dir, "b.txt", "z\n");
    let program = "where 'at.row > 1' { 1, n = function() return at.row end, i = function() return at.input_row end }";
    assert_eq!(hawk(&[program, &a, &b], "").stdout, "y 2 2\nz 3 1\n");
    let run = hawk(&["where(function() return at.input:find('b.txt') end)", &a, &b], "");
    assert_eq!(run.stdout, "z\n");
    assert_eq!(log("where 'at.input == [[-]] and at.row == 4' { 1 }"), "cat\n");
    assert!(failure(&["where 'at.line'"], LOG).contains(r#"at has no "line""#));
}

#[test]
fn at_wins_over_a_column_of_the_same_name() {
    let run = hawk(
        &["-i", "csv", "where 'at.row == 2 and r.at == [[p]]' { 'at' }"],
        "at\no\np\n",
    );
    assert_eq!(run.stdout, "at\np\n");
}

#[test]
fn begin_sets_up_state_that_finish_reports() {
    let program = r#"begin(function() return { sum = 0 } end)
        :match '#r == 3' (function(r, s) s.sum = s.sum + r[2] end)
        :finish(function(s, emit) emit { s.sum, at.row } end)"#;
    assert_eq!(log(program), "10 4\n");
}

#[test]
fn begin_is_given_the_column_names() {
    let program = "begin(function(columns) return columns end):where(function(r, s) return r.id == #s end) { 'id' }";
    assert_eq!(orders(program), "id\n4\n");
    assert_eq!(
        log("begin(function(columns) return { columns } end):finish(function(s, emit) emit { #s } end)"),
        "ann 2 x\nbob 5 y\nEND\ncat 3 z\n0\n"
    );
}

#[test]
fn state_belongs_to_the_stream_after_its_begin() {
    let program = r#"
        local seen = input:begin(function() return { n = 0 } end)
        seen:update(function(r, s) s.n = s.n + 1 return { n = s.n } end):write()
        input:where(function(r, s) return s == nil and at.row == 1 end):select { 1 }:write()
    "#;
    assert_eq!(
        hawk(&["-o", "json", program], "a\nb\n").stdout,
        "{\"n\":1}\n{\"n\":2}\n[\"a\"]\n"
    );
}

#[test]
fn finish_adds_rows_after_those_that_reached_it() {
    let program = "select { 'id' }:finish(function(_, emit) emit { id = 'end' } emit { id = at.row } end)";
    assert_eq!(orders(program), "id\n1\n2\n3\n4\nend\n4\n");
    let error = failure(
        &["-i", "csv", "finish(function(_, emit) emit { total = 1 } end)"],
        ORDERS,
    );
    assert!(error.contains(r#"a row has the column "total""#), "{error}");
}

#[test]
fn update_changes_a_copy_of_the_row() {
    let program = "update(function(r) r.total = r.qty * r.price r.customer = nil r.id = r.id * 10 end)";
    let run = hawk(
        &["-i", "csv", program],
        "id,customer,qty,price\n1,ann,2,5\n2,bob,1,20\n",
    );
    assert_eq!(run.stdout, "id,customer,qty,price,total\n10,,2,5,10\n20,,1,20,20\n");
    assert_eq!(
        log("where '#r == 3':update(function(r) r[2] = r[2] * 2 end)"),
        "ann 4 x\nbob 10 y\ncat 6 z\n"
    );
    assert_eq!(
        nested(&["where 'id == 1':update(function(r) r.customer.country = 'IE' r.items = #r.items end) { 'id', 'customer', 'items' }"]),
        "{\"id\":1,\"customer\":{\"name\":\"ann\",\"country\":\"IE\"},\"items\":2}\n"
    );
}

#[test]
fn insert_adds_rows_a_stream_or_what_a_function_gives() {
    let csv = "id,n\n1,2\n2,0\n";
    let run = hawk(&["-i", "csv", "insert { { id = 9, n = 9 } }"], csv);
    assert_eq!(run.stdout, "id,n\n1,2\n2,0\n9,9\n");
    let run = hawk(&["-i", "csv", "insert(from { { id = 7, n = 1 } })"], csv);
    assert_eq!(run.stdout, "id,n\n1,2\n2,0\n7,1\n");
    let program = "insert(function(r, _, emit) for i = 1, r.n do emit { id = r.id * 10 + i, n = 0 } end end)";
    let run = hawk(&["-i", "csv", program], csv);
    assert_eq!(run.stdout, "id,n\n11,0\n12,0\n1,2\n2,0\n");
    let run = hawk(
        &["-i", "csv", "insert |n > 0 and { id = id + 100, n = 0 } or nil|"],
        csv,
    );
    assert_eq!(run.stdout, "id,n\n101,0\n1,2\n2,0\n");
    let error = failure(&["-i", "csv", "insert(5)"], csv);
    assert!(
        error.contains("insert: expected a list of rows, a stream or a function, got integer"),
        "{error}"
    );
}

#[test]
fn map_may_drop_replace_or_add_rows() {
    let program = r#"where '#r == 3':map(function(r, _, emit)
        if r[1] == "ann" then return false end
        if r[1] == "bob" then emit { "before", "bob" } return { "new", r[3] } end
    end)"#;
    assert_eq!(log(program), "before bob\nnew y\ncat 3 z\n");
    assert!(failure(&["map(function() return 5 end)"], LOG).contains("expected the function to return a table"));
    assert_eq!(
        log("map |r => #r == 3 and r[1] ~= 'ann' and { r[1] } or false|"),
        "bob\ncat\n"
    );
    let error = failure(&["update(function() return false end)"], LOG);
    assert!(
        error.contains("update: the function returned false; map() drops rows"),
        "{error}"
    );
    let error = failure(&["update(function(r, _, emit) emit { 1 } end)"], LOG);
    assert!(error.contains("emit"), "{error}");
    assert!(failure(&["map { x = 1 }"], LOG)
        .contains("map: expected a function, got table; update { ... } changes columns"));
}

#[test]
fn match_action_may_add_rows() {
    let program = r#"match '#r == 3' (function(r, _, emit) emit { r[1], 1 } emit { r[1], 2 } end)"#;
    assert_eq!(log(program), "ann 1\nann 2\nbob 1\nbob 2\ncat 1\ncat 2\n");
}

#[test]
fn stop_drops_the_rest_of_each_input() {
    let dir = dir("stop_drops_the_rest_of_each_input");
    let a = file(&dir, "a.txt", LOG);
    let b = file(&dir, "b.txt", "dan 1 w\nEND\neve 2 v\n");
    assert_eq!(
        hawk(&["stop 'r[1] == [[END]]' { 1 }", &a, &b], "").stdout,
        "ann\nbob\ndan\n"
    );
    let program = "input:stop('#r == 1'):select { 1 }:write() input:where('#r == 3'):select { 3 }:write()";
    assert_eq!(hawk(&[program, &b], "").stdout, "dan\nw\nv\n");
}

#[test]
fn match_all_gives_a_row_to_every_rule_it_passes() {
    let program = r#"match_all "r[2] and r[2] >= 3" { 1 } "r[2] == 5" { 3 } { 0 }"#;
    assert_eq!(log(program), "ann 2 x\nbob\ny\nEND\ncat\n");
    assert_eq!(log(r#"match_all "r[2] == 5" "r[3] == 'y'""#), "bob 5 y\nbob 5 y\n");
}

/// Text rows of a name, a number and a tag, where `ann` appears twice.
const SALES: &str = "ann 2 x\nbob 5 y\nann 3 x\n";

/// Runs a program over `SALES` on standard input and returns its output.
fn sales(program: &str) -> String {
    let run = hawk(&[program], SALES);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

#[test]
fn aggregates_without_other_columns_give_one_row() {
    assert_eq!(sales("{ sum(2), count() }"), "10 3\n");
    assert_eq!(
        sales("{ min(2), max(2), avg(2), first(1), last(1) }"),
        "2 5 3.3333333333333335 ann ann\n"
    );
    assert_eq!(hawk(&["{ sum(1), count(), avg(1) }"], "").stdout, "0 0 \n");
}

#[test]
fn other_columns_of_an_aggregating_select_are_the_groups() {
    assert_eq!(sales("{ 1, n = count(), total = sum(2) }"), "ann 2 5\nbob 1 5\n");
    assert_eq!(
        orders("{ 'customer', spend = sum(function(r) return (r.qty or 0) * r.price end), sold = count('qty') }"),
        "customer,spend,sold\nann,10,1\nbob,20,1\n\"Smith, J\",10.0,1\n"
    );
    assert_eq!(
        hawk(
            &["{ 'k', total = sum('v') }"],
            "{\"k\":\"a\",\"v\":1}\n{\"k\":\"a\",\"v\":2.5}\n{\"k\":\"b\"}\n"
        )
        .stdout,
        "{\"k\":\"a\",\"total\":3.5}\n{\"k\":\"b\",\"total\":0}\n"
    );
}

#[test]
fn groups_are_told_apart_by_value() {
    let run = hawk(&["-i", "csv", "{ 'code', n = count() }"], "code\n7\n007\n7.0\nx\n");
    assert_eq!(run.stdout, "code,n\n7,2\n007,1\nx,1\n");
}

#[test]
fn aggregates_need_values_they_can_use() {
    assert!(failure(&["{ sum(1) }"], SALES).contains(r#"sum: "ann" is not a number"#));
    let mixed = "{\"v\":1}\n{\"v\":[2]}\n";
    assert!(failure(&["{ min('v') }"], mixed).contains("min: cannot order"));
    assert!(failure(&["{ sum() }"], SALES).contains("sum: expected a column"));
    assert!(failure(&["{ sum(count()) }"], SALES).contains("cannot be given an aggregate"));
    assert!(failure(&["match 'true' { sum(2) }"], SALES).contains("a rule cannot have an aggregate"));
}

#[test]
fn sort_orders_rows_and_keeps_text_lines() {
    assert_eq!(sales("sort { desc(2) }"), "bob 5 y\nann 3 x\nann 2 x\n");
    assert_eq!(sales("sort { 1, desc(2) }"), "ann 3 x\nann 2 x\nbob 5 y\n");
    assert_eq!(sales("sort { function(r) return -r[2] end }:head(1)"), "bob 5 y\n");
    assert_eq!(hawk(&["sort { 1 }"], "b   2\na 1\n").stdout, "a 1\nb   2\n");
    assert_eq!(
        orders("sort { desc 'qty', 'id' } { 'id', 'qty' }"),
        "id,qty\n3,4\n1,2\n2,1\n4,\n"
    );
    assert!(failure(&["sort { 'v' }"], "{\"v\":1}\n{\"v\":[2]}\n").contains("sort: cannot order"));
    // Enough rows that the sort meets the pair it cannot order part way, which stops it.
    let mut many: String = (0..3000).map(|v| format!("{{\"v\":{v}}}\n")).collect();
    many += "{\"v\":[1]}\n";
    let stopped = failure(&["sort { 'v' }"], &many);
    assert!(
        stopped.contains("sort: cannot order") && !stopped.contains("panicked"),
        "{stopped}"
    );
    // Whole numbers past 2^53 against floats, which order exactly.
    let numbers = "{\"v\":9007199254740993}\n{\"v\":9007199254740992.0}\n{\"v\":9007199254740991}\n\
                   {\"v\":9007199254740994.0}\n{\"v\":9007199254740992}\n";
    assert_eq!(
        hawk(&["-o", "csv", "sort { 'v' }"], numbers).stdout,
        "v\n9007199254740991\n9007199254740992.0\n9007199254740992\n9007199254740993\n9007199254740994.0\n"
    );
    assert!(failure(&["sort {}"], SALES).contains("sort: no columns given"));
}

#[test]
fn sort_keeps_json_rows() {
    assert_eq!(nested(&["sort { desc 'id' }:head(1)"]), "{\"id\":3,\"a.b\":7}\n");
}

#[test]
fn distinct_passes_the_first_row_with_each_key() {
    assert_eq!(sales("distinct { 1 }"), "ann 2 x\nbob 5 y\n");
    assert_eq!(sales("distinct { 1, 2 }"), SALES);
    assert_eq!(hawk(&["distinct()"], "a  b\nc\na b\n").stdout, "a  b\nc\n");
    assert_eq!(
        sales("distinct { function(r) return r[2] > 2 end } { 1 }"),
        "ann\nbob\n"
    );
}

#[test]
fn aggregates_sort_and_head_combine() {
    assert_eq!(
        sales("select { 1, total = sum(2) }:sort { desc 'total', 1 }:head(1)"),
        "ann 5\n"
    );
    assert_eq!(sales("head(0)"), "");
}

#[test]
fn text_output_has_a_header_only_when_its_source_has_one() {
    assert_eq!(hawk(&["{ user = 1 }"], "ann 1\n").stdout, "ann\n");
    assert_eq!(
        hawk(&["--header", "{ 'user' }"], "user n\nann 1\n").stdout,
        "user\nann\n"
    );
    assert_eq!(hawk(&["-o", "csv", "{ user = 1 }"], "ann 1\n").stdout, "user\nann\n");
}

#[test]
fn reduce_gives_one_row_from_a_running_value() {
    assert_eq!(sales("reduce(0, function(total, r) return total + r[2] end)"), "10\n");
    assert_eq!(
        sales("reduce({ n = 0, most = 0 }, function(t, r) t.n = t.n + 1 t.most = math.max(t.most, r[2]) return t end)"),
        "3 5\n"
    );
    assert_eq!(
        hawk(&["reduce('none', function(_, r) return r[1] end)"], "").stdout,
        "none\n"
    );
    assert_eq!(
        sales("where 'r[1] == [[ann]]':reduce(0, function(n) return n + 1 end):select { n = 1 }:write(nil, { format = 'json' })"),
        "{\"n\":2}\n"
    );
}

/// Orders with a customer and an amount, where order 5 has no amount.
const AMOUNTS: &str = "id,customer,amount\n1,ann,10\n2,bob,5\n3,ann,20\n4,bob,5\n5,ann,\n6,cat,7\n";

/// Runs a program over `AMOUNTS` on standard input and returns its output.
fn amounts(program: &str) -> String {
    let run = hawk(&["-i", "csv", program], AMOUNTS);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

#[test]
fn window_gives_a_running_aggregate_for_each_row() {
    assert_eq!(
        amounts("{ 'id', total = sum('amount'):window() }"),
        "id,total\n1,10\n2,15\n3,35\n4,40\n5,40\n6,47\n"
    );
    assert_eq!(
        hawk(&["{ 1, sum(2):window(), count():window() }"], "a 1\nb 2\n").stdout,
        "a 1 1\nb 3 2\n"
    );
}

#[test]
fn window_by_keeps_a_window_for_each_key() {
    assert_eq!(
        amounts(
            "{ 'id', n = row_number():window { by = 'customer' }, per = sum('amount'):window { by = { 'customer' } } }"
        ),
        "id,n,per\n1,1,10\n2,1,5\n3,2,30\n4,2,10\n5,3,30\n6,1,7\n"
    );
}

#[test]
fn window_frames_count_rows_before_and_after() {
    assert_eq!(
        amounts("{ 'id', last2 = avg('amount'):window { preceding = 1 }, near = sum('amount'):window { preceding = 1, following = 1 } }"),
        "id,last2,near\n1,10,15\n2,7.5,35\n3,12.5,30\n4,12.5,25\n5,5,12\n6,7,7\n"
    );
    assert_eq!(
        amounts("where 'id < 4' { 'id', rest = sum('amount'):window { preceding = 0, following = unbounded } }"),
        "id,rest\n1,35\n2,25\n3,20\n"
    );
}

#[test]
fn window_over_a_whole_partition_gives_each_row_its_share() {
    let program = "select { 'id', 'amount', all = sum('amount'):window { by = 'customer', preceding = unbounded, following = unbounded } }
        :where 'amount' { 'id', share = function(r) return r.amount / r.all end }";
    assert_eq!(
        amounts(program),
        "id,share\n1,0.3333333333333333333333333333333333\n2,0.5\n3,0.6666666666666666666666666666666667\n4,0.5\n6,1\n"
    );
}

#[test]
fn lag_and_lead_read_other_rows() {
    assert_eq!(
        amounts("{ 'id', before = lag('amount'), after = lead('id', 2), same = lag('id'):window { by = 'customer' } }"),
        "id,before,after,same\n1,,3,\n2,10,4,\n3,5,5,1\n4,20,6,2\n5,5,,3\n6,,,\n"
    );
}

#[test]
fn ranks_follow_the_order_of_the_window() {
    assert_eq!(
        amounts("{ 'id', r = rank():window { order = { desc 'amount' } }, d = dense_rank():window { order = { desc 'amount' } } }"),
        "id,r,d\n1,2,2\n2,4,4\n3,1,1\n4,4,4\n5,6,5\n6,3,3\n"
    );
    assert_eq!(
        amounts("{ 'id', place = row_number():window { by = 'customer', order = 'amount' } }"),
        "id,place\n1,1\n2,1\n3,2\n4,2\n5,3\n6,1\n"
    );
}

#[test]
fn an_ordered_window_does_not_reorder_the_output() {
    assert_eq!(
        amounts("{ 'id', top = max('amount'):window { order = { desc 'id' } } }"),
        "id,top\n1,20\n2,20\n3,20\n4,7\n5,7\n6,7\n"
    );
}

#[test]
fn window_options_are_checked() {
    let error = |program: &str| failure(&["-i", "csv", program], AMOUNTS);
    assert!(error("{ sum('amount'), sum('amount'):window() }").contains("cannot be mixed"));
    assert!(error("{ rank() }").contains("rank needs an order"));
    assert!(error("{ cume_dist() }").contains("cume_dist needs an order"));
    assert!(error("{ ntile(0) }").contains("ntile: needs at least 1 bucket"));
    assert!(error("{ nth_value('id', 0) }").contains("rows are counted from 1"));
    assert!(error("{ sum('id'):window { preceding = { 1, 2 } } }").contains("needs a >= b"));
    assert!(error("{ sum('id'):window { following = { 2, 1 } } }").contains("needs a <= b"));
    assert!(error("{ sum('id'):window { preceding = { 2, 1 }, following = 1 } }").contains("a pair gives both ends"));
    assert!(error("{ lag('id'):window { preceding = 2 } }").contains("lag: takes no preceding or following"));
    assert!(error("{ sum('id'):window { preceding = -2 } }").contains("preceding must be a number of rows"));
    assert!(error("{ sum('id'):window { rows = 2 } }").contains(r#"unknown option "rows""#));
    assert!(error("{ sum('id'):window { by = desc 'id' } }").contains("desc() is for order"));
    assert!(error("{ lag() }").contains("lag: expected a column"));
    assert!(error("{ sum('customer'):window() }").contains(r#"sum: "ann" is not a number"#));
}

#[test]
fn a_pair_gives_a_frame_on_one_side_of_the_row() {
    assert_eq!(
        amounts("{ 'id', prior = sum('amount'):window { preceding = { 2, 1 } }, before = sum('amount'):window { preceding = { unbounded, 1 } } }"),
        "id,prior,before\n1,0,0\n2,10,10\n3,15,15\n4,25,35\n5,25,40\n6,5,40\n"
    );
    assert_eq!(
        amounts("{ 'id', next2 = sum('amount'):window { following = { 1, 2 } }, left = count():window { following = { 1, unbounded } } }"),
        "id,next2,left\n1,25,5\n2,25,4\n3,5,3\n4,7,2\n5,7,1\n6,0,0\n"
    );
    assert_eq!(
        amounts("{ 'id', low = min('amount'):window { by = 'customer', preceding = { 1, 1 } } }"),
        "id,low\n1,\n2,\n3,10\n4,5\n5,20\n6,\n"
    );
}

#[test]
fn ntile_percent_rank_and_cume_dist_place_a_row_in_its_window() {
    let program =
        "{ 'id', tile = ntile(4):window { order = 'amount' }, pr = percent_rank():window { order = 'amount' },
        cd = cume_dist():window { order = 'amount' } }";
    assert_eq!(
        amounts(program), "id,tile,pr,cd\n1,2,0.6,0.6666666666666666\n2,1,0,0.3333333333333333\n3,3,0.8,0.8333333333333334\n4,1,0,0.3333333333333333\n5,4,1,1\n6,2,0.4,0.5\n");
    assert_eq!(
        amounts("where 'id < 3' { 'id', tile = ntile(5) }"),
        "id,tile\n1,1\n2,2\n"
    );
}

#[test]
fn nth_value_reads_a_row_of_the_frame() {
    assert_eq!(
        amounts("{ 'id', second = nth_value('id', 2):window { order = 'amount', following = unbounded }, so_far = nth_value('id', 2) }"),
        "id,second,so_far\n1,4,\n2,4,2\n3,4,2\n4,4,2\n5,4,2\n6,4,2\n"
    );
}

#[test]
fn an_aggregate_with_where_takes_in_only_some_rows() {
    assert_eq!(
        amounts("{ 'customer', n = count(), big = count():where 'amount > 5', top = max('amount'):where(function(r) return r.id < 3 end) }"),
        "customer,n,big,top\nann,3,2,10\nbob,2,0,5\ncat,1,1,\n"
    );
    assert_eq!(
        amounts("{ 'id', big = sum('amount'):where('amount > 5'):window() }"),
        "id,big\n1,10\n2,10\n3,30\n4,30\n5,30\n6,37\n"
    );
}

#[test]
fn exclude_leaves_rows_near_the_current_one_out_of_the_frame() {
    let program = "{ 'id',
        others = sum('amount'):window { preceding = unbounded, following = unbounded, exclude = 'current' },
        group = count():window { order = 'amount', preceding = unbounded, following = unbounded, exclude = 'group' },
        ties = count():window { order = 'amount', preceding = unbounded, following = unbounded, exclude = 'ties' } }";
    assert_eq!(
        amounts(program),
        "id,others,group,ties\n1,37,5,6\n2,42,4,5\n3,27,5,6\n4,42,4,5\n5,47,5,6\n6,40,5,6\n"
    );
}

#[test]
fn a_range_frame_measures_the_order_column() {
    let program = "{ 'id',
        near = count():window { order = 'amount', unit = 'range', preceding = 3, following = 3 },
        upto = sum('amount'):window { order = 'amount', unit = 'range' },
        above = count():window { order = { desc 'amount' }, unit = 'range', preceding = 5 } }";
    assert_eq!(
        amounts(program),
        "id,near,upto,above\n1,2,27,1\n2,3,10,4\n3,1,47,1\n4,3,10,4\n5,1,47,1\n6,4,17,2\n"
    );
}

#[test]
fn a_groups_frame_counts_groups_of_equal_rows() {
    assert_eq!(
        amounts("{ 'id', g = sum('amount'):window { order = 'amount', unit = 'groups', preceding = 1 } }"),
        "id,g\n1,17\n2,10\n3,30\n4,10\n5,20\n6,17\n"
    );
}

#[test]
fn ignore_nulls_passes_over_rows_without_a_value() {
    let program = "{ 'id', prev = lag('amount'):window { ignore_nulls = true }, kept = last_value('amount'):window { ignore_nulls = true },
        last = last_value('amount'), first = first_value('id'):window { by = 'customer' } }";
    assert_eq!(
        amounts(program),
        "id,prev,kept,last,first\n1,,10,10,1\n2,10,5,5,2\n3,5,20,20,1\n4,20,5,5,2\n5,5,5,,1\n6,5,7,7,6\n"
    );
}

#[test]
fn frame_options_are_checked() {
    let error = |program: &str| failure(&["-i", "csv", program], AMOUNTS);
    assert!(error("{ sum('id'):window { unit = 'range', preceding = 2 } }").contains("needs exactly one order column"));
    assert!(
        error("{ sum('id'):window { order = 'customer', unit = 'range', preceding = 2 } }")
            .contains("needs numbers or times to order by")
    );
    assert!(error("{ sum('id'):window { unit = 'days' } }").contains("unit must be"));
    assert!(error("{ sum('id'):window { exclude = 'all' } }").contains("exclude must be"));
    assert!(error("{ sum('id'):window { ignore_nulls = true } }").contains("an aggregate always skips nulls"));
    assert!(error("{ rank():window { order = 'id', exclude = 'ties' } }").contains("rank: takes no exclude"));
    assert!(error("{ rank():where 'id > 1' }").contains("rank: takes no where"));
    assert!(error("{ sum('id'):where(3) }").contains("expected a function or a string"));
}

#[test]
fn update_keeps_fields_that_are_null() {
    let run = hawk(
        &["-i", "csv", "update(function(r) r.seen = true end)"],
        "id,a\n1,\n2,7\n",
    );
    assert_eq!(run.stdout, "id,a,seen\n1,,true\n2,7,true\n", "{}", run.stderr);
    let program = "update(function(r) r.b = nil; r.c = null; r.had = has(r, 'a'); r.lacks = has(r, 'z') end)";
    let run = hawk(&[program], "{\"a\":null,\"b\":2,\"c\":3}\n");
    assert_eq!(
        run.stdout, "{\"a\":null,\"c\":null,\"had\":true,\"lacks\":false}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-o", "json", "{ a = |r => has(r, 'a')|, z = |r => has(r, 'z')| }"],
        "{\"a\":null}\n",
    );
    assert_eq!(run.stdout, "{\"a\":true,\"z\":false}\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "update(function(r) r.a = nil end)"], "id,a\n1,5\n");
    assert_eq!(run.stdout, "id,a\n1,\n", "{}", run.stderr);
    let run = hawk(&["update(function(r) r[2] = nil end)"], "a b c\nd e f\n");
    assert_eq!(run.stdout, "a  c\nd  f\n", "{}", run.stderr);
}

#[test]
fn null_writes_a_null_into_a_table() {
    let run = hawk(
        &["update(function(r) return { id = r.id, note = null, tags = { 1, null, 3 } } end)"],
        "{\"id\":1}\n",
    );
    assert_eq!(
        run.stdout, "{\"id\":1,\"note\":null,\"tags\":[1,null,3]}\n",
        "{}",
        run.stderr
    );
}

/// Payments with a column for each kind of scalar that text converts to.
const PAYMENTS: &str = "id,customer,amount,price,addr\n\
    0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b,ann,0.1,1.50 EUR,10.1.2.3\n\
    0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c,bob,0.2,2.25 EUR,192.168.0.9\n\
    0188A1B2C3D47E5F8A9B0C1D2E3F4A5D,ann,0.7,3.00 EUR,10.9.9.9\n";

/// Runs a program over `PAYMENTS` on standard input and returns its output.
fn payments(program: &str) -> String {
    let run = hawk(&["-i", "csv", program], PAYMENTS);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

#[test]
fn cast_converts_a_column_and_it_is_written_in_one_form() {
    assert_eq!(
        payments("{ id = cast('id', uuid), addr = cast(5, ip) }"), "id,addr\n0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b,10.1.2.3\n0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c,192.168.0.9\n0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5d,10.9.9.9\n");
    assert_eq!(
        payments("head(1) { net = cast('amount', money, 'usd', 2), none = cast('missing', decimal) }"),
        "net,none\n0.10 USD,\n"
    );
    let error = failure(&["-i", "csv", "{ a = cast('amount', uuid) }"], PAYMENTS);
    assert!(error.contains(r#""0.1" is not a uuid"#), "{error}");
    let error = failure(&["-i", "csv", "{ a = cast('amount', 'decimal') }"], PAYMENTS);
    assert!(error.contains("cast: expected a column and a type"), "{error}");
}

#[test]
fn decimals_and_money_aggregate_exactly() {
    assert_eq!(
        payments(
            "{ 'customer', a = sum(cast('amount', decimal)), p = sum(cast('price', money)),
            mean = avg(cast('price', money)), top = max(cast('price', money)) }"
        ),
        "customer,a,p,mean,top\nann,0.8,4.50 EUR,2.25 EUR,3.00 EUR\nbob,0.2,2.25 EUR,2.25 EUR,2.25 EUR\n"
    );
    assert_eq!(
        payments("select { price = cast('price', money) }:sort { desc 'price' }"),
        "price\n3.00 EUR\n2.25 EUR\n1.50 EUR\n"
    );
    assert_eq!(
        payments("select { amount = function(r) return decimal(r.amount) * 0 + decimal('1.50') end }:select { 'amount', n = count() }"),
        "amount,n\n1.50,3\n"
    );
}

#[test]
fn scalars_take_arithmetic_and_comparison_in_functions() {
    assert_eq!(
        payments(
            "select { 'customer', price = cast('price', money), amount = cast('amount', decimal) }
            :select { 'customer', gross = function(r) return r.price * 1.2 end,
                currency = function(r) return r.price.currency end, more = function(r) return r.amount + 1 end }"
        ),
        "customer,gross,currency,more\nann,1.800 EUR,EUR,1.1\nbob,2.700 EUR,EUR,1.2\nann,3.600 EUR,EUR,1.7\n"
    );
    assert_eq!(
        payments(
            "where(function(r) return ip(r.addr):within('10.0.0.0/8') and decimal(r.amount) > 0.5 end) { 'addr' }"
        ),
        "addr\n10.9.9.9\n"
    );
    assert_eq!(
        payments("select { amount = cast('amount', decimal) }:where 'amount >= decimal(\"0.2\")'"),
        "amount\n0.2\n0.7\n"
    );
    let error = failure(
        &[
            "-i",
            "csv",
            "update(function(r) r.t = money(r.price) + money(1, 'USD') end)",
        ],
        PAYMENTS,
    );
    assert!(
        error.contains("cannot work out EUR + USD: the currencies differ"),
        "{error}"
    );
}

#[test]
fn money_with_decimal_places_is_rounded_to_them() {
    assert_eq!(
        payments("{ gross = function(r) return money(r.amount, 'EUR', 2) * 1.25 end, third = function(r) return money(10, 'EUR', 2) / 3 end }"),
        "gross,third\n0.13 EUR,3.33 EUR\n0.25 EUR,3.33 EUR\n0.88 EUR,3.33 EUR\n"
    );
}

#[test]
fn format_writes_a_value_in_a_chosen_form() {
    assert_eq!(
        payments("head(1) { price = function(r) return format(money(r.price) * 1000, 2, '%c %a') end,
            plain = function(r) return format(money(r.amount, 'EUR', 2), '%c %a') end,
            amount = function(r) return format(r.amount, 3) end, id = function(r) return format(uuid(r.id), 'plain') end,
            raw = function(r) return format(bytes(r.customer), 'base64') end, none = function(r) return format(r.missing, 2) end }"),
        "price,plain,amount,id,raw,none\nEUR 1500.00,EUR 0.10,0.100,0188a1b2c3d47e5f8a9b0c1d2e3f4a5b,YW5u,\n"
    );
    let error = failure(
        &["-i", "csv", "{ a = function(r) return format(r.customer, 2) end }"],
        PAYMENTS,
    );
    assert!(error.contains("format: string has no decimal places"), "{error}");
}

#[test]
fn a_128_bit_integer_holds_what_a_lua_integer_cannot() {
    assert_eq!(
        payments(
            "head(1) { n = function() return int128(2) * int128('9223372036854775807') end,
            top = function() return int128('170141183460469231731687303715884105720') + 7 end }"
        ),
        "n,top\n18446744073709551614,170141183460469231731687303715884105727\n"
    );
    let error = failure(
        &[
            "-i",
            "csv",
            "{ n = function() return int128('170141183460469231731687303715884105727') + 1 end }",
        ],
        PAYMENTS,
    );
    assert!(error.contains("does not fit in 128 bits"), "{error}");
}

#[test]
fn json_writes_scalars_as_strings_and_exact_numbers_as_numbers() {
    let run = hawk(
        &["-i", "csv", "-o", "json", "head(1) { id = cast('id', uuid), amount = cast('amount', decimal), price = cast('price', money),
            n = function() return int128(2) * int128('9223372036854775807') end, b = function() return bytes('hi') end }"],
        PAYMENTS,
    );
    assert_eq!(
        run.stdout,
        "{\"id\":\"0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b\",\"amount\":0.1,\"price\":\"1.50 EUR\",\"n\":18446744073709551614,\"b\":\"6869\"}\n",
        "{}",
        run.stderr
    );
}

/// Events with a time, a level and a length in milliseconds. The fourth has no offset
/// and the last no time.
const EVENTS: &str = "ts,level,ms\n2024-03-01T12:00:10Z,low,10\n2024-03-01T12:01:20Z,high,30\n\
    2024-03-01T12:01:50Z,medium,20\n2024-03-01 12:07:30,high,50\n,low,5\n";

/// Runs a program over `EVENTS` on standard input and returns its output.
fn events(program: &str) -> String {
    let run = hawk(&["-i", "csv", program], EVENTS);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

#[test]
fn bucket_groups_rows_by_spans_of_time() {
    assert_eq!(
        events("{ minute = bucket('ts', minutes(1)), n = count(), total = sum('ms') }"),
        "minute,n,total\n2024-03-01T12:00:00Z,1,10\n2024-03-01T12:01:00Z,2,50\n2024-03-01T12:07:00Z,1,50\n,1,5\n"
    );
    assert_eq!(
        events("head(1) { day = function(r) return bucket(date(timestamp(r.ts)), days(7)) end }"),
        "day\n2024-02-29\n"
    );
    let error = failure(&["-i", "csv", "{ b = bucket('level', minutes(1)) }"], EVENTS);
    assert!(
        error.contains(r#"bucket: "low" is not a timestamp, a datetime or a date"#),
        "{error}"
    );
}

#[test]
fn a_range_frame_over_times_takes_a_duration() {
    assert_eq!(
        events("{ 'ms', recent = sum('ms'):window { order = cast('ts', timestamp), unit = 'range', preceding = minutes(2) } }"),
        "ms,recent\n10,10\n30,40\n20,60\n50,50\n5,5\n"
    );
    let error = failure(
        &[
            "-i",
            "csv",
            "{ sum('ms'):window { order = 'ms', preceding = seconds(5) } }",
        ],
        EVENTS,
    );
    assert!(error.contains("must be a number of rows"), "{error}");
}

#[test]
fn dates_and_times_take_arithmetic_parts_and_formats() {
    let program = "head(2):select { ts = cast('ts', timestamp) }:select {
        later = function(r) return r.ts + hours(1.5) end, since = function(r) return r.ts - timestamp('2024-03-01') end,
        year = function(r) return r.ts.year end, day = function(r) return date(r.ts) end,
        text = function(r) return format(r.ts, '%d/%m/%Y %H:%M') end, late = function(r) return time(r.ts) > time('12:01') end }";
    assert_eq!(
        events(program), "later,since,year,day,text,late\n2024-03-01T13:30:10Z,12h 10s,2024,2024-03-01,01/03/2024 12:00,false\n2024-03-01T13:31:20Z,12h 1m 20s,2024,2024-03-01,01/03/2024 12:01,true\n");
    assert_eq!(
        hawk(
            &["{ at = cast(1, timestamp, '%d/%b/%Y:%H:%M:%S') }"],
            "10/Oct/2000:13:55:36 GET\n"
        )
        .stdout,
        "2000-10-10T13:55:36Z\n"
    );
    let error = failure(&["-i", "csv", "{ d = cast('level', date) }"], EVENTS);
    assert!(error.contains(r#""low" is not a date"#), "{error}");
}

#[test]
fn an_enum_orders_by_its_list() {
    let program = "level = enum { 'low', 'medium', 'high' }
        return select { 'ms', level = cast('level', level) }:where 'level >= \"medium\"':sort { desc 'level' }";
    assert_eq!(events(program), "ms,level\n30,high\n50,high\n20,medium\n");
    let program = "level = enum { 'low', 'medium', 'high' }
        return select { top = max(cast('level', level)), least = min(cast('level', level)) }";
    assert_eq!(events(program), "top,least\nhigh,low\n");
    let error = failure(&["-i", "csv", "{ l = cast('level', enum { 'low', 'high' }) }"], EVENTS);
    assert!(error.contains(r#""medium" is not one of low, high"#), "{error}");
    let error = failure(&["-i", "csv", "{ l = cast('level', enum { 'low', 'low' }) }"], EVENTS);
    assert!(
        error.contains("enum: expected a list of labels, each given once"),
        "{error}"
    );
}

/// Three moments in the summer of 2024, the last written without an offset.
const MOMENTS: &str = "ts,amount\n2024-07-01T12:00:00Z,2.5\n2024-06-30T23:30:00Z,3.5\n2024-07-01 09:00:00,0.125\n";

/// Runs a program over `MOMENTS` on standard input and returns its output.
fn moments(program: &str) -> String {
    let run = hawk(&["-i", "csv", program], MOMENTS);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

#[test]
fn a_zone_reads_the_clock_somewhere() {
    assert_eq!(
        moments("{ at = cast('ts', timestamp, 'Europe/London'), wall = function(r) return datetime(timestamp(r.ts), 'America/New_York') end,
            day = function(r) return date(timestamp(r.ts), 'Europe/London') end, text = function(r) return format(timestamp(r.ts), '%H:%M %Z', 'Asia/Tokyo') end }"), "at,wall,day,text\n2024-07-01T12:00:00Z,2024-07-01T08:00:00,2024-07-01,21:00 JST\n2024-06-30T23:30:00Z,2024-06-30T19:30:00,2024-07-01,08:30 JST\n2024-07-01T08:00:00Z,2024-07-01T05:00:00,2024-07-01,18:00 JST\n");
    assert_eq!(
        moments("where 'at.row < 3' { day = function(r) return bucket(datetime(timestamp(r.ts), 'Europe/London'), days(1)) end, n = count() }"),
        "day,n\n2024-07-01T00:00:00,2\n"
    );
    assert_eq!(
        moments(
            "head(1) { at = function() return timestamp('01/07/2024 13:00', '%d/%m/%Y %H:%M', 'Europe/London') end }"
        ),
        "at\n2024-07-01T12:00:00Z\n"
    );
    let error = failure(&["-i", "csv", "{ a = cast('ts', timestamp, 'Mars/Phobos') }"], MOMENTS);
    assert!(error.contains(r#""Mars/Phobos" is not a time zone"#), "{error}");
}

#[test]
fn money_rounds_by_the_mode_it_is_given() {
    assert_eq!(
        moments(
            "{ even = cast('amount', money, 'EUR', 0, 'half_even'), up = cast('amount', money, 'EUR', 0),
            cut = cast('amount', money, 'EUR', 2, 'down') }"
        ),
        "even,up,cut\n2 EUR,3 EUR,2.50 EUR\n4 EUR,4 EUR,3.50 EUR\n0 EUR,0 EUR,0.12 EUR\n"
    );
    let error = failure(
        &["-i", "csv", "{ a = cast('amount', money, 'EUR', 2, 'nearest') }"],
        MOMENTS,
    );
    assert!(error.contains(r#""nearest" is not a rounding mode"#), "{error}");
}

#[test]
fn lag_and_lead_take_a_default_and_nth_value_counts_from_the_end() {
    assert_eq!(
        amounts("{ 'id', before = lag('amount', 1, 0), after = lead('id', 2, 'none'), last2 = nth_value('id', -2):window { following = unbounded } }"),
        "id,before,after,last2\n1,0,3,5\n2,10,4,5\n3,5,5,5\n4,20,6,5\n5,5,none,5\n6,,none,5\n"
    );
}

#[test]
fn a_range_frame_takes_fractions_and_exact_numbers() {
    assert_eq!(
        payments("{ near = count():window { order = 'amount', unit = 'range', preceding = 0.15 },
            exact = count():window { order = cast('amount', decimal), unit = 'range', preceding = 0.5, following = 0.5 } }"),
        "near,exact\n1,2\n2,3\n1,2\n"
    );
    assert_eq!(
        events("{ 'ms', recent = count():window { order = cast('ts', timestamp), unit = 'range', preceding = seconds(30.5) } }"),
        "ms,recent\n10,1\n30,1\n20,2\n50,1\n5,1\n"
    );
}

#[test]
fn a_window_held_in_a_variable_is_shared_by_columns() {
    assert_eq!(
        amounts("w = { by = 'customer', order = 'id' } return select { 'id', n = row_number():window(w), total = sum('amount'):window(w) }"),
        "id,n,total\n1,1,10\n2,1,5\n3,2,30\n4,2,10\n5,3,30\n6,1,7\n"
    );
}

/// Runs `program` in a directory that holds `orders.csv`, `people.csv`, `a.txt` and
/// `b.txt`, where `{dir}` in the program is that directory, and returns its output.
fn joined(test: &str, program: &str) -> Run {
    let dir = dir(test);
    file(
        &dir,
        "orders.csv",
        "id,customer,amount\n1,ann,10\n2,bob,5\n3,ann,20\n4,zed,1\n",
    );
    file(
        &dir,
        "people.csv",
        "customer,city,amount\nann,Paris,0\nbob,Rome,0\ncat,Oslo,0\n",
    );
    file(&dir, "a.txt", "ann 1\nbob 2\n");
    file(&dir, "b.txt", "ann x\ncat y\n");
    let program = program.replace("{dir}", dir.to_str().unwrap());
    hawk(&[&program], "")
}

#[test]
fn join_pairs_rows_with_equal_keys() {
    let run = joined(
        "join_inner",
        "source('{dir}/orders.csv'):join(source('{dir}/people.csv'), 'customer', { amount = 'amount_right' }):write()",
    );
    assert_eq!(
        run.stdout, "id,customer,amount,city,amount_right\n1,ann,10,Paris,0\n2,bob,5,Rome,0\n3,ann,20,Paris,0\n",
        "{}",
        run.stderr
    );
    let run = joined(
        "join_full",
        "source('{dir}/orders.csv'):full_join(source('{dir}/people.csv'), 'customer', { amount = 'amount2' }):write()",
    );
    assert_eq!(
        run.stdout,
        "id,customer,amount,city,amount2\n1,ann,10,Paris,0\n2,bob,5,Rome,0\n3,ann,20,Paris,0\n4,zed,1,,\n,cat,,Oslo,0\n",
        "{}", run.stderr
    );
}

#[test]
fn join_kinds_keep_rows_without_a_pair_or_only_test_for_one() {
    let kind = |kind: &str| {
        let program = format!(
            "source('{{dir}}/orders.csv'):{kind}_join(source('{{dir}}/people.csv'), {{ customer = 'customer' }}, {{ amount = false }}):select {{ 'id' }}:write()"
        );
        joined(&format!("join_{kind}"), &program).stdout
    };
    assert_eq!(kind("left"), "id\n1\n2\n3\n4\n");
    assert_eq!(kind("right"), "id\n1\n2\n3\n\"\"\n");
    assert_eq!(kind("semi"), "id\n1\n2\n3\n");
    assert_eq!(kind("anti"), "id\n4\n");
}

#[test]
fn join_works_by_position_and_with_itself() {
    let run = joined(
        "join_text",
        "source('{dir}/a.txt'):full_join(source('{dir}/b.txt'), 1):write()",
    );
    assert_eq!(run.stdout, "ann 1 ann x\nbob 2  \n  cat y\n", "{}", run.stderr);
    let run = joined(
        "join_cross",
        "source('{dir}/a.txt'):cross_join(source('{dir}/b.txt')) { 2, 4 }:write()",
    );
    assert_eq!(run.stdout, "1 x\n1 y\n2 x\n2 y\n", "{}", run.stderr);
    let run = joined(
        "join_self",
        "o = source('{dir}/orders.csv') o:join(o, 'customer', { id = 'id2', amount = false }):where 'id < id2' { 'id', 'id2' }:write()",
    );
    assert_eq!(run.stdout, "id,id2\n1,3\n", "{}", run.stderr);
}

#[test]
fn join_pairs_columns_whose_names_differ() {
    let program = r#"
        a = from { { region = "eu", cust = 1, amount = 10 }, { region = "us", cust = 1, amount = 30 } }
        b = from { { region = "eu", id = 1, "full name" = "ann" }, { region = "us", id = 1, "full name" = "bob" } }
        a:join(b, { "region", cust = "id" }) { "region", "amount", "full name" }:write()
    "#;
    let run = hawk(&["-o", "csv", "-e", program], "");
    assert_eq!(
        run.stdout, "region,amount,full name\neu,10,ann\nus,30,bob\n",
        "{}",
        run.stderr
    );
}

#[test]
fn join_options_are_checked() {
    let error = |test: &str, call: &str| {
        let program = format!("source('{{dir}}/a.txt'):{call}:write()");
        joined(test, &program).stderr
    };
    assert!(error("join_no_keys", "left_join(source('{dir}/b.txt'))").contains("left_join: needs key columns"));
    assert!(
        error("join_cross_keys", "cross_join(source('{dir}/b.txt'), 1)").contains("cross_join: takes no key columns")
    );
    assert!(error("join_function", "join(source('{dir}/b.txt'), |r => r[1]|)")
        .contains("join: a condition takes the two rows"));
}

#[test]
fn streams_combine_as_sets_of_rows() {
    let run = |test: &str, op: &str| {
        let program = format!(
            "source('{{dir}}/orders.csv'):select {{ 'customer' }}:{op}(source('{{dir}}/people.csv'):select {{ 'customer' }}):write()"
        );
        joined(test, &program).stdout
    };
    assert_eq!(
        run("set_concat", "concat"),
        "customer\nann\nbob\nann\nzed\nann\nbob\ncat\n"
    );
    assert_eq!(run("set_union", "union"), "customer\nann\nbob\nzed\ncat\n");
    assert_eq!(run("set_intersect", "intersect"), "customer\nann\nbob\n");
    assert_eq!(run("set_except", "except"), "customer\nzed\n");
}

#[test]
fn more_aggregates_describe_a_group() {
    assert_eq!(
        amounts("{ 'customer', kinds = count_distinct('amount'), mid = median('amount'), p90 = percentile('amount', 0.9),
            all = collect('id'), ids = string_agg('id', '+'), big = any(function(r) return r.amount and r.amount > 9 end),
            every = all(function(r) return r.id > 1 end) }"), "customer,kinds,mid,p90,all,ids,big,every\nann,2,15,19,\"[1,3,5]\",1+3+5,true,false\nbob,1,5,5,\"[2,4]\",2+4,false,true\ncat,1,7,7,[6],6,false,true\n");
    assert_eq!(
        amounts("{ sd = stddev('amount'), var = variance('amount'), one = stddev(function(r) return r.id == 1 and 1 or nil end) }"), "sd,var,one\n6.268971207462991,39.3,\n");
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "json",
            "{ rows = collect() }:select { n = |#rows|, first = |rows[1].customer| }",
        ],
        AMOUNTS,
    );
    assert_eq!(run.stdout, "{\"n\":6,\"first\":\"ann\"}\n", "{}", run.stderr);
    let error = failure(&["-i", "csv", "{ collect('id', 'amount') }"], AMOUNTS);
    assert!(error.contains("collect: takes one argument, not 2"), "{error}");
    let error = failure(&["-i", "csv", "{ percentile('amount', 90) }"], AMOUNTS);
    assert!(error.contains("the fraction is from 0 to 1"), "{error}");
    let error = failure(&["-i", "csv", "{ median('customer') }"], AMOUNTS);
    assert!(error.contains(r#"percentile: "ann" is not a number"#), "{error}");
}

#[test]
fn rollup_cube_and_grouping_sets_add_subtotals() {
    let select = "select { 'customer', big = function(r) return (r.amount or 0) > 6 end, total = sum('amount') }";
    assert_eq!(
        amounts(&format!("{select}:rollup()")),
        "customer,big,total\nann,true,30\nbob,false,10\nann,false,0\ncat,true,7\nann,,30\nbob,,10\ncat,,7\n,,47\n"
    );
    assert_eq!(
        amounts(&format!("{select}:cube():where 'not customer'")),
        "customer,big,total\n,true,37\n,false,10\n,,47\n"
    );
    assert_eq!(
        amounts(&format!("{select}:grouping_sets {{ 'customer', {{}} }}")),
        "customer,big,total\nann,,30\nbob,,10\ncat,,7\n,,47\n"
    );
    let error = failure(&["-i", "csv", &format!("{select}:grouping_sets {{ 'city' }}")], AMOUNTS);
    assert!(error.contains(r#""city" is not a key column"#), "{error}");
    let error = failure(&["-i", "csv", "select { 'id' }:rollup()"], AMOUNTS);
    assert!(error.contains("rollup: follows a select with aggregates"), "{error}");
}

#[test]
fn skip_tail_and_sample_limit_rows() {
    assert_eq!(amounts("skip(4) { 'id' }"), "id\n5\n6\n");
    assert_eq!(amounts("tail(2) { 'id' }"), "id\n5\n6\n");
    assert_eq!(amounts("sort { desc 'id' }:skip(1):head(2) { 'id' }"), "id\n5\n4\n");
    let sampled = amounts("sample(3, 7) { 'id' }");
    assert_eq!(sampled.lines().count(), 4, "{sampled}");
    assert_eq!(sampled, amounts("sample(3, 7) { 'id' }"));
    let ids: Vec<u32> = sampled.lines().skip(1).map(|id| id.parse().unwrap()).collect();
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{sampled}");
    assert_eq!(amounts("sample(1.0) { n = count() }"), "n\n6\n");
    assert_eq!(amounts("sample(0.0) { n = count() }"), "n\n0\n");
    assert_eq!(amounts("sample(9) { n = count() }"), "n\n6\n");
    let error = failure(&["-i", "csv", "sample(1.5)"], AMOUNTS);
    assert!(
        error.contains("sample: expected a number of rows, or a fraction"),
        "{error}"
    );
}

#[test]
fn nulls_first_puts_missing_values_before_the_rest() {
    assert_eq!(amounts("sort { nulls_first 'amount' }:head(2) { 'id' }"), "id\n5\n2\n");
    assert_eq!(
        amounts("sort { nulls_first(desc 'amount') }:head(2) { 'id' }"),
        "id\n5\n3\n"
    );
    assert_eq!(
        amounts("select { 'id', place = row_number():window { order = { nulls_first 'amount' } } }:head(1)"),
        "id,place\n1,5\n"
    );
}

#[test]
fn text_is_matched_with_regular_expressions() {
    assert_eq!(
        amounts("where 'matches(customer, \"^[ab]\") and id > 2' { 'id' }"),
        "id\n3\n4\n5\n"
    );
    assert_eq!(amounts("where 'like(customer, \"_o%\")' { 'id' }"), "id\n2\n4\n");
    assert_eq!(
        amounts("head(1) { first = function(r) return capture('2024-03-01', '(\\\\d+)-(\\\\d+)') end,
            both = function(r) local y, m = capture('2024-03-01', '(\\\\d+)-(\\\\d+)') return y .. '/' .. m end,
            whole = function(r) return capture(r.customer, 'n+') end, none = function(r) return capture(r.customer, 'z') end,
            swap = function(r) return replace('ann lee', '(\\\\w+) (\\\\w+)', '$2 $1') end,
            parts = function(r) return #split('a, b,c', ',\\\\s*') end, missing = function(r) return matches(r.nothing, 'a') end }"),
        "first,both,whole,none,swap,parts,missing\n2024,2024/03,nn,,lee ann,3,false\n"
    );
    let error = failure(&["-i", "csv", "where 'matches(customer, \"(\")'"], AMOUNTS);
    assert!(error.contains(r#""(" is not a pattern"#), "{error}");
}

/// Sales by region and quarter, with tags as a JSON array.
const QUARTERS: &str = r#"{"region":"north","quarter":"q1","amount":10,"tags":["a","b"]}
{"region":"north","quarter":"q2","amount":20,"tags":[]}
{"region":"south","quarter":"q1","amount":5,"tags":["c"]}
{"region":"north","quarter":"q1","amount":1}
"#;

/// Runs a program over `QUARTERS` on standard input, writing CSV, and returns its output.
fn quarters(program: &str) -> String {
    let run = hawk(&["-o", "csv", program], QUARTERS);
    assert!(run.success, "{}", run.stderr);
    run.stdout
}

#[test]
fn pivot_turns_values_of_a_column_into_columns() {
    assert_eq!(
        quarters("pivot { 'region', on = 'quarter', value = sum('amount') }"),
        "region,q1,q2\nnorth,11,20\nsouth,5,\n"
    );
    assert_eq!(
        quarters("pivot { 'region', on = 'quarter', value = count(), columns = { 'q2', 'q3' } }"),
        "region,q2,q3\nnorth,1,0\nsouth,0,0\n"
    );
    assert_eq!(
        quarters("pivot { on = 'region', value = max('amount') }"),
        "north,south\n20,5\n"
    );
    let error = failure(&["pivot { 'region', on = 'quarter' }"], QUARTERS);
    assert!(error.contains("pivot: needs on and value"), "{error}");
}

#[test]
fn unpivot_turns_columns_into_rows() {
    let wide = "region,q1,q2\nnorth,11,20\nsouth,5,\n";
    let run = hawk(
        &[
            "-i",
            "csv",
            "unpivot { 'q1', 'q2', name = 'quarter', value = 'amount' }",
        ],
        wide,
    );
    assert_eq!(
        run.stdout, "region,quarter,amount\nnorth,q1,11\nnorth,q2,20\nsouth,q1,5\nsouth,q2,\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-i", "csv", "unpivot { 'q1', 'q2' }:where 'value'"], wide);
    assert_eq!(
        run.stdout, "region,name,value\nnorth,q1,11\nnorth,q2,20\nsouth,q1,5\n",
        "{}",
        run.stderr
    );
    let error = failure(&["-i", "csv", "unpivot { 'q9' }"], wide);
    assert!(error.contains(r#"unpivot: a row has no column "q9""#), "{error}");
}

#[test]
fn unnest_gives_a_row_for_each_item_of_an_array() {
    assert_eq!(
        quarters("unnest 'tags' { 'region', 'tags' }"),
        "region,tags\nnorth,a\nnorth,b\nsouth,c\n"
    );
    assert_eq!(
        quarters("unnest('tags', { keep_empty = true }) { 'region', 'tags' }"),
        "region,tags\nnorth,a\nnorth,b\nnorth,\nsouth,c\nnorth,\n"
    );
    assert_eq!(quarters("unnest 'region':head(1) { 'region' }"), "region\nnorth\n");
}

/// Makes a SQLite database in the directory of `test` with an `orders` table that has a
/// column of each declared type that is converted, and returns its path.
fn database(test: &str, extra: &str) -> String {
    let path = dir(test).join("shop.db");
    let _ = fs::remove_file(&path);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(&format!(
            "create table orders (id integer, customer text, total decimal(10,2), paid boolean, at timestamp,
                day date, ref uuid, tags json, raw blob);
             insert into orders values
                (1, 'ann', '12.50', 1, '2024-03-01T12:00:00Z', '2024-03-01', '0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b', '[\"a\",\"b\"]', x'6869'),
                (2, 'bob', '0.10', 0, '2024-03-02 08:30:00', 'soon', null, '{{\"k\":1}}', null),
                (3, 'ann', '7.25', 1, null, null, null, null, null);
             {extra}"
        ))
        .unwrap();
    path.to_str().unwrap().to_string()
}

#[test]
fn a_sqlite_table_is_read_with_its_types() {
    let path = database("sqlite_types", "");
    let run = hawk(&["{ 'id', 'total', 'paid', 'at', 'day', 'ref', 'raw' }", &path], "");
    assert_eq!(
        run.stdout,
        "id,total,paid,at,day,ref,raw\n\
         1,12.5,true,2024-03-01T12:00:00Z,2024-03-01,0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b,6869\n\
         2,0.1,false,2024-03-02T08:30:00,soon,,\n3,7.25,true,,,,\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-o", "json", "where 'id < 3' { 'id', 'tags', kind = function(r) return r.at.kind end, sum = function(r) return r.total + r.total end }", &path], "");
    assert_eq!(
        run.stdout,
        "{\"id\":1,\"tags\":[\"a\",\"b\"],\"kind\":\"timestamp\",\"sum\":25.0}\n{\"id\":2,\"tags\":{\"k\":1},\"kind\":\"datetime\",\"sum\":0.2}\n",
        "{}",
        run.stderr
    );
}

#[test]
fn a_sqlite_source_takes_a_query_or_a_table() {
    let path = database(
        "sqlite_query",
        "create table people (name text, city text); insert into people values ('ann', 'Paris');",
    );
    let run = hawk(
        &[
            "--query",
            "select customer, sum(total) as spent from orders group by customer",
            "where 'spent > 1'",
            &path,
        ],
        "",
    );
    assert_eq!(run.stdout, "customer,spent\nann,19.75\n", "{}", run.stderr);
    let run = hawk(&["--table", "people", "{ 'city' }", &path], "");
    assert_eq!(run.stdout, "city\nParis\n", "{}", run.stderr);
    let program = format!(
        "source('{path}', {{ table = 'orders' }}):join(source('{path}', {{ query = 'select name as customer, city from people' }}), 'customer') {{ 'id', 'city' }}:write()"
    );
    let run = hawk(&[&program], "");
    assert_eq!(run.stdout, "id,city\n1,Paris\n3,Paris\n", "{}", run.stderr);
    let error = hawk(&["{ 'id' }", &path], "").stderr;
    assert!(
        error.contains("has more than one table (orders, people); give a table or a query"),
        "{error}"
    );
    let error = hawk(&["--table", "missing", "{ 'id' }", &path], "").stderr;
    assert!(error.contains("cannot query"), "{error}");
    let error = hawk(&["--table", "orders", "{ 'id' }"], "id\n1\n").stderr;
    assert!(
        error.contains(r#""table" applies to a database and a spreadsheet only"#),
        "{error}"
    );
}

/// Starts hawk listening with `args`, calls `send` once it says it is listening, with the
/// address it gave, and returns what it wrote when it ended.
fn listening(args: &[&str], send: impl FnOnce(&str)) -> Run {
    use std::io::{BufRead, BufReader, Read};
    let mut child = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    match line.trim().strip_prefix("hawk: listening on ") {
        Some(address) => send(address),
        None => {
            let _ = child.kill();
        }
    }
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    let output = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: line + &rest,
        success: output.status.success(),
        code: output.status.code(),
    }
}

#[test]
fn rows_arrive_over_a_tcp_socket() {
    use std::net::TcpStream;
    let program = "select { 'customer', total = sum('amount') }:sort { 'customer' }";
    let run = listening(
        &["--connections", "2", "-o", "csv", program, "tcp://127.0.0.1:0"],
        |address| {
            let address = address.strip_prefix("tcp://").unwrap();
            let mut first = TcpStream::connect(address).unwrap();
            let mut second = TcpStream::connect(address).unwrap();
            first.write_all(b"{\"customer\":\"ann\",\"amount\":1}\n").unwrap();
            second
                .write_all(b"{\"customer\":\"bob\",\"amount\":5}\n{\"customer\":\"ann\",")
                .unwrap();
            second.write_all(b"\"amount\":2}").unwrap();
        },
    );
    assert_eq!(run.stdout, "customer,total\nann,3\nbob,5\n", "{}", run.stderr);
}

#[test]
fn csv_arrives_over_a_unix_socket_with_a_header_from_each_connection() {
    use std::os::unix::net::UnixStream;
    let socket = dir("listen_unix").join("hawk.sock");
    let address = format!("unix://{}", socket.display());
    let program = format!(
        "source('{address}', {{ format = 'csv', connections = 2 }}):where 'n > 1' {{ 'n' }}:sort {{ 'n' }}:write()"
    );
    let run = listening(&[&program], |_| {
        UnixStream::connect(&socket)
            .unwrap()
            .write_all(b"n,m\n1,a\n2,b\n")
            .unwrap();
        UnixStream::connect(&socket).unwrap().write_all(b"n,m\n3,c\n").unwrap();
    });
    assert_eq!(run.stdout, "n\n2\n3\n", "{}", run.stderr);
    assert!(!socket.exists());
    let error = failure(&["--connections", "2", "{ 1 }"], "a\n");
    assert!(
        error.contains(r#""connections" applies to an input that listens"#),
        "{error}"
    );
}

/// Runs `program` from a file, calls `send` with the address it serves once it says
/// it serves, then stops it with SIGTERM and returns what it wrote.
fn serving(test: &str, program: &str, send: impl FnOnce(&str)) -> Run {
    serving_in(&dir(test), program, send)
}

/// `serving()` in a folder that is there.
fn serving_in(dir: &Path, program: &str, send: impl FnOnce(&str)) -> Run {
    use std::io::{BufRead, BufReader, Read};
    let path = file(dir, "serve.lua", program);
    let mut child = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(["-f", &path])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    if let Some(address) = line.trim().strip_prefix("hawk: serving ") {
        let address = address.strip_prefix("http://").or(address.strip_prefix("hawk://"));
        send(address.expect("an address"));
    }
    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    let output = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: line + &rest,
        success: output.status.success(),
        code: output.status.code(),
    }
}

/// Sends one HTTP/1.1 request and gives the status, the headers in lower case, and the
/// body, with chunked encoding undone.
fn request(address: &str, head: &str, body: &str) -> (u16, String, String) {
    use std::io::Read;
    use std::net::TcpStream;
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "{head}\r\nhost: hawk\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (top, mut rest) = response.split_once("\r\n\r\n").unwrap();
    let status = top.split(' ').nth(1).unwrap().parse().unwrap();
    let headers = top.to_ascii_lowercase();
    if !headers.contains("transfer-encoding: chunked") {
        return (status, headers, rest.to_string());
    }
    let mut body = String::new();
    loop {
        let (size, after) = rest.split_once("\r\n").unwrap();
        let size = usize::from_str_radix(size, 16).unwrap();
        if size == 0 {
            break;
        }
        body.push_str(&after[..size]);
        rest = &after[size + 2..];
    }
    (status, headers, body)
}

#[test]
fn a_program_serves_its_streams_over_http() {
    let program = r#"
        local orders = from { { id = 1, customer = "ann", qty = 2 }, { id = 2, customer = "bob", qty = 1 } }
        local api = serve "http://127.0.0.1:0"
        api:get("/orders", function(req) return orders end)
        api:get("/orders/{customer}", function(req)
          return orders:where(function(row) return row.customer == req.params.customer end)
        end)
        api:get("/hello", function(req) return "hello " .. req.query.name end)
        api:get("/object", function(req) return { n = 1 } end)
        api:post("/echo", function(req) return req:rows():select { "b" } end)
        api:get("/teapot", function(req) return response { status = 418, headers = { ["X-Kind"] = "tea" }, body = "short" } end)
        api:get("/status", function(req) return { status = 418 } end)
        api:get("/bad", function(req) return response { code = 1 } end)
        api:get("/broken", function(req) error("it broke") end)
    "#;
    let run = serving("serve_http", program, |address| {
        let (status, headers, body) = request(address, "GET /orders HTTP/1.1", "");
        assert_eq!(status, 200);
        assert!(headers.contains("content-type: application/json"), "{headers}");
        assert_eq!(
            body,
            "[{\"id\":1,\"customer\":\"ann\",\"qty\":2},\n{\"id\":2,\"customer\":\"bob\",\"qty\":1}]\n"
        );
        let (_, headers, body) = request(address, "GET /orders/bob HTTP/1.1\r\naccept: text/csv", "");
        assert!(headers.contains("content-type: text/csv"), "{headers}");
        assert_eq!(body, "id,customer,qty\n2,bob,1\n");
        let (_, _, body) = request(address, "GET /orders/ann HTTP/1.1\r\naccept: application/x-ndjson", "");
        assert_eq!(body, "{\"id\":1,\"customer\":\"ann\",\"qty\":2}\n");
        assert_eq!(request(address, "GET /orders HTTP/1.1\r\naccept: image/png", "").0, 406);
        assert_eq!(request(address, "GET /hello?name=a+b HTTP/1.1", "").2, "hello a b");
        assert_eq!(request(address, "GET /object HTTP/1.1", "").2, "{\"n\":1}\n");
        let echoed = request(address, "POST /echo HTTP/1.1\r\ncontent-type: text/csv", "a,b\n1,2\n");
        assert_eq!(echoed.2, "[{\"b\":2}]\n");
        let (status, headers, body) = request(address, "GET /teapot HTTP/1.1", "");
        assert_eq!((status, body.as_str()), (418, "short"));
        assert!(headers.contains("x-kind: tea"), "{headers}");
        assert_eq!(request(address, "GET /status HTTP/1.1", "").2, "{\"status\":418}\n");
        let (status, _, body) = request(address, "GET /bad HTTP/1.1", "");
        assert_eq!(status, 500);
        assert!(body.contains("response: unknown option \\\"code\\\""), "{body}");
        let (status, _, body) = request(address, "GET /broken HTTP/1.1", "");
        assert_eq!(status, 500);
        assert!(body.contains("it broke"), "{body}");
        assert_eq!(request(address, "GET /nowhere HTTP/1.1", "").0, 404);
        let (status, headers, _) = request(address, "DELETE /orders HTTP/1.1", "");
        assert_eq!(status, 405);
        assert!(headers.contains("allow: get"), "{headers}");
        let (_, _, body) = request(address, "GET /nowhere HTTP/1.1", "");
        assert_eq!(
            body,
            "{\"code\":\"not_found\",\"message\":\"no route matches the path\",\"details\":null,\"hint\":null}\n"
        );
    });
    assert!(run.success, "{}", run.stderr);
    assert!(run.stderr.contains(" GET /orders/bob 200 "), "{}", run.stderr);
    assert!(run.stderr.contains("hawk: GET /broken: "), "{}", run.stderr);
    assert!(run.stderr.contains("stack traceback:"), "{}", run.stderr);
}

#[test]
fn a_model_answers_queries_and_pages_its_streams() {
    let program = r#"
        local orders = from {
          { id = 1, customer = "ann", qty = 2 }, { id = 2, customer = "bob", qty = 1, note = "rush" },
          { id = 3, customer = "cy", qty = 4 }, { id = 4, customer = "ann", qty = 7, note = "gift" },
        }
        local secret = "kept"
        serve("http://127.0.0.1:0"):model("/data", { orders = orders }, { limit = 3, timeout = "1s", memory = "32M" })
    "#;
    let run = serving("serve_model", program, |address| {
        let post = |query: &str| request(address, "POST /data HTTP/1.1", query);
        let refused = |query: &str, message: &str| {
            let (status, _, body) = post(query);
            assert_eq!(status, 400, "{query}: {body}");
            assert!(body.starts_with("{\"code\":\"bad_request\",\"message\":"), "{body}");
            assert!(body.contains(message), "{query}: {body}");
        };
        assert_eq!(
            post("orders:where |qty > 1|:select { \"id\" }").2,
            "[{\"id\":1},\n{\"id\":3},\n{\"id\":4}]\n"
        );
        assert_eq!(
            post("orders:select { \"customer\", total = sum(\"qty\") }:sort { desc \"total\" }:head(1)").2,
            "[{\"customer\":\"ann\",\"total\":9}]\n"
        );
        let (_, headers, body) = request(
            address,
            "POST /data HTTP/1.1\r\naccept: text/csv",
            "local big = orders:where \"qty >= 2\"\nreturn big:select { \"customer\" }",
        );
        assert!(headers.contains("content-type: text/csv"), "{headers}");
        assert_eq!(body, "customer\nann\ncy\nann\n");
        assert_eq!(post("orders").2.matches("\"id\"").count(), 3);
        assert_eq!(post("from { { a = 1 } }").2, "[{\"a\":1}]\n");
        assert_eq!(post("1 + 2").2, "3\n");
        refused("orders:write \"out.csv\"", "a query cannot use write()");
        refused("orders:snapshot()", "a query cannot use snapshot()");
        refused("source \"serve.lua\"", "global 'source'");
        refused("io.open \"serve.lua\"", "field 'open'");
        refused("os.execute \"true\"", "field 'execute'");
        refused("orders:where \"os.execute('true')\"", "field 'execute'");
        refused("orders:where |getmetatable('')|", "global 'getmetatable'");
        refused("secret .. \"\"", "global 'secret'");
        refused("load \"return 1\"", "global 'load'");
        refused("orders:where(function(row) os.exit(1) end)", "field 'exit'");
        refused("orders:where(|exit(1)|)", "global 'exit'");
        refused("orders:begin(function() exit(1) end)", "global 'exit'");
        refused("orders:update(function(row) io.write(\"x\") end)", "field 'write'");
        refused("orders:finish(function() print(\"x\") end)", "global 'print'");
        refused(
            "orders:reduce(0, function(sum, row) return require(\"os\") end)",
            "global 'require'",
        );
        assert_eq!(post("orders:where(|_ENV.io or _G|)").2, "[]\n");
        refused("while true do end", "the query ran past its limit of 1s");
        refused(
            "string.rep(\"x\", 1 << 30)",
            "the query used more than its 32 MB of memory",
        );
        refused("sum \"qty\"", "an aggregate goes in a select");
        refused("orders:wher \"qty\"", "method 'wher'");
        assert_eq!(post("orders:head(1):select { \"id\" }").2, "[{\"id\":1}]\n");
        let get = |path: &str| request(address, &format!("GET {path} HTTP/1.1"), "");
        assert_eq!(
            get("/data/orders?offset=1&limit=1").2,
            "[{\"id\":2,\"customer\":\"bob\",\"qty\":1,\"note\":\"rush\"}]\n"
        );
        assert_eq!(get("/data/orders").2.matches("\"id\"").count(), 3);
        assert_eq!(get("/data/orders?customer=ann").0, 400);
        assert_eq!(get("/data/orders?limit=many").0, 400);
        assert_eq!(get("/data/nothing").0, 404);
        assert_eq!(get("/data").0, 405);
    });
    assert!(run.success, "{}", run.stderr);
    assert!(run.stderr.contains(" POST /data 200 "), "{}", run.stderr);
    assert!(run.stderr.contains(" POST /data 400 "), "{}", run.stderr);
}

#[test]
fn an_mcp_endpoint_lists_its_streams_and_answers_queries_as_tools() {
    let program = r#"
        local orders = from {
          { id = 1, customer = "ann", qty = 2 }, { id = 2, customer = "bob", qty = 1 },
          { id = 3, customer = "cy", qty = 4 }, { id = 4, customer = "ann", qty = 7 },
        }
        serve("http://127.0.0.1:0"):mcp("/mcp", { orders = orders }, { timeout = "1s" })
    "#;
    let run = serving("serve_mcp", program, |address| {
        let post = |message: &str| request(address, "POST /mcp HTTP/1.1\r\ncontent-type: application/json", message);
        let call = |tool: &str, arguments: &str| {
            let message = format!(
                r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
            );
            let (status, _, body) = post(&message);
            assert_eq!(status, 200, "{body}");
            serde_json::from_str::<serde_json::Value>(&body).unwrap()
        };
        let (status, headers, body) = post(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        );
        assert_eq!(status, 200, "{body}");
        assert!(headers.contains("content-type: application/json"), "{headers}");
        assert!(body.contains(r#""protocolVersion":"2025-06-18""#), "{body}");
        assert!(body.contains(r#""tools":{}"#), "{body}");
        assert_eq!(post(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).0, 202);
        let (_, _, tools) = post(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
        assert!(
            tools.contains(r#""name":"streams""#) && tools.contains(r#""name":"query""#),
            "{tools}"
        );
        let streams = call("streams", "{}");
        assert_eq!(
            streams["result"]["content"][0]["text"],
            r#"[{"columns":["id","customer","qty"],"name":"orders"}]"#
        );
        let answer = call(
            "query",
            r#"{"query":"orders:select { \"customer\", total = sum(\"qty\") }"}"#,
        );
        assert_eq!(answer["result"]["isError"], false, "{answer}");
        assert_eq!(
            answer["result"]["content"][0]["text"],
            r#"[{"customer":"ann","total":9},{"customer":"bob","total":1},{"customer":"cy","total":4}]"#
        );
        let refused = call("query", r#"{"query":"io.open \"serve.lua\""}"#);
        assert_eq!(refused["result"]["isError"], true, "{refused}");
        assert!(refused["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("field 'open'"));
        let slow = call("query", r#"{"query":"while true do end"}"#);
        assert_eq!(
            slow["result"]["content"][0]["text"],
            "the query ran past its limit of 1s"
        );
        assert!(call("nothing", "{}")["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no tool"));
        assert_eq!(request(address, "GET /mcp HTTP/1.1", "").0, 405);
        let from = |origin: &str| {
            let head = format!("POST /mcp HTTP/1.1\r\ncontent-type: application/json\r\norigin: {origin}");
            request(address, &head, r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).0
        };
        assert_eq!(from("http://localhost:3000"), 200);
        assert_eq!(from("http://127.0.0.1"), 200);
        assert_eq!(from("http://[::1]:8080"), 200);
        assert_eq!(from("https://evil.example"), 403);
        assert_eq!(from("http://localhost.evil.example"), 403);
    });
    assert!(run.success, "{}", run.stderr);
}

#[test]
fn mcp_answers_messages_on_standard_input_and_keeps_standard_output_for_replies() {
    let dir = dir("mcp_stdio");
    let program = file(
        &dir,
        "stdio.lua",
        r#"
        local orders = from { { id = 1, qty = 2 }, { id = 2, qty = 5 } }
        mcp({ orders = orders })
        orders:write()
        print("from the program")
        "#,
    );
    let messages = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"query","arguments":{"query":"orders:where |qty > 3|"}}}"#,
    ];
    let run = hawk(&["-f", &program], &(messages.join("\n") + "\n"));
    assert!(run.success, "{}", run.stderr);
    let replies: Vec<serde_json::Value> = run
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2, "{}", run.stdout);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(replies[1]["id"], 2);
    assert_eq!(replies[1]["result"]["content"][0]["text"], r#"[{"id":2,"qty":5}]"#);
    assert!(
        run.stderr.contains("hawk: serving MCP on standard input"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("from the program"), "{}", run.stderr);
}

/// The replies `hawk mcp` with `args` gives to `calls`, each a tool's name and its
/// arguments, by their ids.
fn mcp_calls(args: &[&str], calls: &[(&str, &str)]) -> (Vec<serde_json::Value>, Run) {
    let mut messages = vec![r#"{"jsonrpc":"2.0","id":0,"method":"tools/list"}"#.to_string()];
    for (id, (tool, arguments)) in calls.iter().enumerate() {
        messages.push(format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#,
            id + 1
        ));
    }
    let mut all = vec!["mcp"];
    all.extend_from_slice(args);
    let run = hawk(&all, &(messages.join("\n") + "\n"));
    let replies = run
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (replies, run)
}

/// The text of a tool's reply, and whether it is an error.
fn told(reply: &serde_json::Value) -> (String, bool) {
    let result = &reply["result"];
    (
        result["content"][0]["text"].as_str().unwrap_or_default().to_string(),
        result["isError"] == true,
    )
}

#[test]
fn hawk_mcp_runs_programs_over_the_files_of_its_root_alone() {
    let dir = dir("mcp_files");
    let root = dir.join("root");
    fs::create_dir_all(root.join("logs")).unwrap();
    file(&root, "orders.csv", "id,customer,qty\n1,ann,3\n2,bob,7\n3,ann,9\n");
    file(
        &root,
        "logs/app.log",
        "1 INFO ok\n2 ERROR disk full\n3 ERROR net down\n",
    );
    file(&dir, "secret.csv", "a\n1\n");
    std::os::unix::fs::symlink(dir.join("secret.csv"), root.join("link.csv")).unwrap();
    let root = root.to_str().unwrap();
    let (replies, run) = mcp_calls(
        &["--root", root],
        &[
            ("describe", r#"{"file":"orders.csv"}"#),
            (
                "run",
                r#"{"program":"where |qty > 5| { \"customer\" }","files":["orders.csv"]}"#,
            ),
            (
                "run",
                r#"{"program":"select { \"customer\", n = sum(\"qty\") }","files":["orders.csv"],"output":"json"}"#,
            ),
            (
                "run",
                r#"{"program":"where \"matches(r[0], 'disk|net')\" { 1 }","files":["logs/app.log"]}"#,
            ),
            ("run", r#"{"program":"head(1)","files":["../secret.csv"]}"#),
            ("run", r#"{"program":"head(1)","files":["link.csv"]}"#),
            ("run", r#"{"program":"source \"/etc/hostname\""}"#),
            ("run", r#"{"program":"source \"-\""}"#),
            ("run", r#"{"program":"write \"out.csv\"","files":["orders.csv"]}"#),
            ("run", r#"{"program":"for i = 1, 1e9 do print(i) end","bytes":20}"#),
            (
                "run",
                r#"{"program":"local names = {} for name in pairs(_ENV) do names[#names + 1] = name end table.sort(names) return table.concat(names, ' ')"}"#,
            ),
            ("run", r#"{"program":"return io, os.execute, load, require, env"}"#),
            ("run", r#"{"program":"head(1)","files":["../missing.csv"]}"#),
            ("run", r#"{"program":"source \"/no/such/file\""}"#),
            ("run", r#"{"program":"head(1)","files":["missing.csv"]}"#),
        ],
    );
    assert!(run.success, "{}", run.stderr);
    let names: Vec<&str> = replies[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["run", "describe"]);
    let (described, _) = told(&replies[1]);
    assert!(
        described.starts_with("format: csv\ncolumns: id, customer, qty\n"),
        "{described}"
    );
    assert_eq!(told(&replies[2]), ("customer\nbob\nann\n".to_string(), false));
    assert_eq!(
        told(&replies[3]).0,
        "{\"customer\":\"ann\",\"n\":12}\n{\"customer\":\"bob\",\"n\":7}\n"
    );
    assert_eq!(told(&replies[4]), ("2\n3\n".to_string(), false));
    for (reply, message) in [
        (&replies[5], "is outside"),
        (&replies[6], "is outside"),
        (&replies[7], "is outside"),
        (&replies[8], "only files are read here"),
        (&replies[9], "started without --write"),
    ] {
        let (text, error) = told(reply);
        assert!(error && text.contains(message), "{message}: {text}");
    }
    assert_eq!(
        told(&replies[10]),
        (
            "1\n2\n3\n4\n5\n6\n7\n8\n9\n(cut at 20 bytes; filter, aggregate or head() the rows, or ask for more bytes)\n"
                .to_string(),
            false
        )
    );
    let (names, _) = told(&replies[11]);
    for denied in [
        "archive", "env", "every", "exit", "logs", "mcp", "response", "serve", "store",
    ] {
        assert!(!names.split(' ').any(|name| name == denied), "{denied}: {names}");
    }
    assert!(names.split(' ').any(|name| name == "source"), "{names}");
    assert_eq!(told(&replies[12]), ("nil\tnil\tnil\tnil\tnil\n".to_string(), false));
    for (reply, message) in [
        (&replies[13], "is outside"),
        (&replies[14], "is outside"),
        (&replies[15], "cannot open missing.csv"),
    ] {
        let (text, error) = told(reply);
        assert!(error && text.contains(message), "{message}: {text}");
    }
    assert!(!dir.join("root/out.csv").exists());
}

#[test]
fn hawk_mcp_writes_with_write_and_serves_a_programs_model_beside_its_files() {
    let dir = dir("mcp_program");
    file(&dir, "orders.csv", "id,qty\n1,3\n2,7\n");
    let program = file(
        &dir,
        "serve.lua",
        r#"
        print("before mcp()")
        mcp { orders = source "orders.csv" }
        "#,
    );
    let root = dir.to_str().unwrap();
    let (replies, run) = mcp_calls(
        &["--root", root, "--write", "-f", &program],
        &[
            ("query", r#"{"query":"orders:where |qty > 5|"}"#),
            ("run", r#"{"program":"write \"big.csv\"","files":["orders.csv"]}"#),
        ],
    );
    assert!(run.success, "{}", run.stderr);
    assert!(run.stderr.contains("before mcp()"), "{}", run.stderr);
    let names: Vec<&str> = replies[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["streams", "query", "run", "describe"]);
    assert_eq!(told(&replies[1]), (r#"[{"id":2,"qty":7}]"#.to_string(), false));
    assert_eq!(told(&replies[2]), (String::new(), false));
    assert_eq!(fs::read_to_string(dir.join("big.csv")).unwrap(), "id,qty\n1,3\n2,7\n");
    let quiet = file(&dir, "quiet.lua", "local x = 1");
    let run = hawk(&["mcp", "--root", root, "-f", &quiet], "");
    assert!(!run.success);
    assert!(run.stderr.contains("did not call mcp()"), "{}", run.stderr);
}

#[test]
fn hawk_mcp_describes_rows_too_large_to_show_by_their_structure() {
    let dir = dir("mcp_structure");
    let packages: String = (0..2000)
        .map(|n| format!("[[package]]\nname = \"package-{n}\"\nsize = {n}\n"))
        .collect();
    file(&dir, "large.toml", &format!("version = 4\n{packages}"));
    file(&dir, "small.toml", "version = 4\n[owner]\nname = \"ann\"\n");
    file(&dir, "app.log", "1 INFO ok\n2 ERROR disk full\n");
    let wide = format!("\u{20ac}{}", "\u{20ac}".repeat(100));
    file(&dir, "wide.log", &wide);
    let (replies, run) = mcp_calls(
        &["--root", dir.to_str().unwrap()],
        &[
            ("describe", r#"{"file":"large.toml"}"#),
            ("describe", r#"{"file":"small.toml"}"#),
            ("describe", r#"{"file":"app.log"}"#),
            (
                "run",
                r#"{"program":"source(\"large.toml\", { rows = \"package\" }):select { n = count() }"}"#,
            ),
            (
                "run",
                r#"{"program":"where \"r[2] == 'ERROR'\" { 0 }","files":["app.log"],"output":"text"}"#,
            ),
            ("run", r#"{"program":"{ \"r[0]\" }","files":["app.log"]}"#),
            (
                "run",
                r#"{"program":"head(1)","files":["wide.log"],"output":"text","bytes":10}"#,
            ),
        ],
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        told(&replies[1]).0,
        "format: toml\ncolumns: version, package\n\
         structure of the first rows, which are too large to show:\n\
         { version: number, package: list of { name: text, size: number } }\n"
    );
    assert_eq!(
        told(&replies[2]).0,
        "format: toml\ncolumns: version, owner\nfirst rows:\n{\"version\":4,\"owner\":{\"name\":\"ann\"}}\n"
    );
    assert_eq!(
        told(&replies[3]).0,
        "format: text\ncolumns: none, so fields are read by position\n\
         first rows:\n[1,\"INFO\",\"ok\"]\n[2,\"ERROR\",\"disk\",\"full\"]\n"
    );
    assert_eq!(told(&replies[4]), ("n\n2000\n".to_string(), false));
    assert_eq!(told(&replies[5]), ("2 ERROR disk full\n".to_string(), false));
    let (text, error) = told(&replies[6]);
    assert!(error && text.contains("0 and not \"r[0]\""), "{text}");
    let (text, error) = told(&replies[7]);
    assert!(
        !error && text.starts_with("\u{20ac}\u{20ac}\u{20ac}\n(cut at 10 bytes"),
        "{text}"
    );
}

#[test]
fn hawk_mcp_hides_dotted_paths_without_hidden_and_refuses_a_broad_default_root() {
    let dir = dir("mcp_hidden");
    let root = dir.join("root");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join("sub")).unwrap();
    file(&root, ".env", "TOKEN=s3cret\n");
    file(&root, ".git/config", "a\n1\n");
    file(&root, "data.csv", "a\n1\n");
    std::os::unix::fs::symlink(root.join(".env"), root.join("plain.csv")).unwrap();
    let calls = [
        ("run", r#"{"program":"head(1)","files":[".env"]}"#),
        ("run", r#"{"program":"head(1)","files":[".git/config"]}"#),
        ("run", r#"{"program":"head(1)","files":["plain.csv"]}"#),
        ("run", r#"{"program":"head(1)","files":["sub/../data.csv"]}"#),
    ];
    let root_name = root.to_str().unwrap();
    let (replies, run) = mcp_calls(&["--root", root_name], &calls);
    assert!(run.success, "{}", run.stderr);
    for reply in &replies[1..4] {
        let (text, error) = told(reply);
        assert!(error && text.contains("started without --hidden"), "{text}");
    }
    assert_eq!(told(&replies[4]), ("a\n1\n".to_string(), false));
    let (replies, run) = mcp_calls(&["--root", root_name, "--hidden"], &calls[..1]);
    assert!(run.success, "{}", run.stderr);
    let (text, error) = told(&replies[1]);
    assert!(!error && text.contains("s3cret"), "{text}");

    let served = |folder: &Path, home: &Path| {
        Command::new(env!("CARGO_BIN_EXE_hawk"))
            .arg("mcp")
            .current_dir(folder)
            .env("HOME", home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    for folder in [Path::new("/"), &root] {
        let output = served(folder, &root);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{}", folder.display());
        assert!(stderr.contains("holds too much to serve by default"), "{stderr}");
    }
    let output = served(&root.join("sub"), &root);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn a_request_body_that_does_not_fit_its_schema_gets_422() {
    let program = r#"
        local order = schema { id = types.integer, qty = types.integer { min = 1 } }
        local api = serve "http://127.0.0.1:0"
        api:post("/orders", function(req)
          req:rows { schema = order }:write("saved.csv")
          return response { status = 201 }
        end)
    "#;
    let dir = dir("serve_schema");
    let run = serving("serve_schema", program, |address| {
        let json = "POST /orders HTTP/1.1\r\ncontent-type: application/json";
        let (status, _, body) = request(address, json, r#"[{"id":1,"qty":2},{"id":"x","qty":0,"more":1}]"#);
        assert_eq!(status, 422, "{body}");
        assert_eq!(
            body,
            "{\"code\":\"invalid\",\"message\":\"the rows do not fit the schema\",\"details\":[\
             {\"field\":\"more\",\"message\":\"is not in the schema\",\"row\":2},\
             {\"field\":\"id\",\"message\":\"\\\"x\\\" is not an integer\",\"row\":2},\
             {\"field\":\"qty\",\"message\":\"is below 1\",\"row\":2}],\"hint\":null}\n"
        );
        assert!(!dir.join("saved.csv").exists());
        let csv = "POST /orders HTTP/1.1\r\ncontent-type: text/csv";
        assert_eq!(request(address, csv, "id,qty\n1,2\n2,3\n").0, 201);
    });
    assert!(run.success, "{}", run.stderr);
    assert_eq!(fs::read_to_string(dir.join("saved.csv")).unwrap(), "id,qty\n1,2\n2,3\n");
}

#[test]
fn serving_is_refused_in_the_repl_that_reads_lines() {
    let run = hawk(&["--repl"], "serve 'http://127.0.0.1:0'\n");
    assert!(
        run.stderr.contains("only the full-screen REPL serves"),
        "{}",
        run.stderr
    );
}

/// A server of hawk's own protocol, which `peer()` connects to.
const PEERS: &str = r#"
    local shop = store("data")
    orders = shop:table("orders", schema({
        id = types.integer, customer = types.text, qty = types.optional(types.integer),
        at = types.optional(types.timestamp),
    }, { key = "id" }))
    shop:table("log", schema({ n = types.integer }, { key = "n" }))
    orders:upsert { { id = 1, customer = "ann", qty = 5 }, { id = 2, customer = "bob" }, { id = 3, customer = "ann", qty = 9 } }
    local server = serve("hawk://127.0.0.1:0", { token = "secret" })
    server:store("shop", shop, { timeout = "1s" })
"#;

/// Serves `PEERS` while `send` runs, which is given its address.
fn peers(test: &str, send: impl FnOnce(&str)) {
    let mut sent = false;
    let run = serving(test, PEERS, |address| {
        send(address);
        sent = true;
    });
    assert!(sent && run.success, "{}", run.stderr);
}

/// Runs `program` in another hawk, where `shop` is the store that `PEERS` serves.
fn peer(address: &str, program: &str) -> Run {
    let connect =
        format!("shop = connect('hawk://{address}/shop', {{ token = 'secret' }}); orders = shop:table('orders')");
    hawk(&[&format!("{connect}\n{program}")], "")
}

#[test]
fn a_peer_reads_and_writes_the_rows_of_a_store() {
    peers("peer_rows", |address| {
        let run = peer(
            address,
            r#"
            local row = orders:get(1)
            print(row.customer, row.qty, orders:get(2).qty == null, orders:get(7))
            local made = orders:insert { id = 4, customer = "cat", at = timestamp("2024-03-01T00:00:00Z") }
            print(made.id, made.at, made.qty == null)
            print(orders:insert { { id = 5, customer = "dan" }, { id = 6, customer = "eve" } })
            print(orders:upsert(from { { id = 6, customer = "fay", qty = 1 } }))
            print(orders:update { id = 6, qty = 2 }.customer)
            print(orders:delete(5), orders:delete { id = 5 })
            for _, bad in ipairs {
                function() orders:insert { id = 1, customer = "ann" } end,
                function() orders:insert { id = "x", customer = "ann" } end,
                function() orders:insert { { id = 8, customer = "ok" }, { id = 1, customer = "ann" } } end,
                function() orders:update { id = 70, qty = 1 } end,
                function() shop:table("none"):get(1) end,
                function() orders:delete(function(r) return true end) end,
            } do
                local _, error = pcall(bad)
                print((tostring(error):gsub("\nstack.*", "")))
            end
            print(orders:get(8))
            "#,
        );
        assert!(run.success, "{}", run.stderr);
        let lines: Vec<&str> = run.stdout.lines().collect();
        assert_eq!(
            lines[..6],
            [
                "ann\t5\ttrue\tnil",
                "4\t2024-03-01T00:00:00Z\ttrue",
                "2",
                "1",
                "fay",
                "true\tfalse"
            ],
            "{}",
            run.stdout
        );
        for (line, expected) in lines[6..].iter().zip([
            "insert: orders: a row has this key",
            "id",
            "orders: a row has this key",
            "update: orders: no row has this key",
            "the store has no table called \"none\"",
            "a function is for the server to run",
            "nil",
        ]) {
            assert!(line.contains(expected), "{line} lacks {expected}");
        }
        assert_eq!(lines.len(), 13, "{}", run.stdout);
    });
}

/// A function runs on the server as one transaction, with the locals and constants it
/// reads, and a local that holds a table of the server's is that table there.
#[test]
fn a_peer_sends_a_function_to_run() {
    peers("peer_run", |address| {
        let run = peer(
            address,
            r##"
            local shop, orders = shop, orders
            local least <const> = 4
            local who, since = "ann", timestamp("2024-01-01T00:00:00Z")
            shop:run(function(most)
                return orders:rows():where(|qty >= least and qty <= most and customer == who|):select { "id", "qty" }
            end, 6):write()
            print(shop:run(function(a, ...) return a.n, select("#", ...), since, nil, "end" end, { n = 2.5 }, nil, 1))
            print(shop:run(function() return shop:table("orders"):get(3).qty end))
            print(shop:run("orders:get(...).customer", 2))
            print(shop:run("local n = ...; return n * 2", 4))
            local function add(n)
                log:insert { n = n }
                if n > 1 then error("too many") end
                return log:rows():select { n = count() }
            end
            shop:transaction(add, 1):write()
            local _, failed = pcall(function() return shop:transaction(add, 2) end)
            print((tostring(failed):gsub("\nstack.*", "")))
            print(shop:run("log:get(2)"))
            "##,
        );
        assert!(run.success, "{}", run.stderr);
        // Rows that are none still have their columns.
        let none = file(&dir("peer_none"), "none.csv", "");
        let program = format!("shop:run('orders:rows():where(|id > 100|)'):write('{none}')");
        assert!(peer(address, &program).success);
        assert_eq!(std::fs::read_to_string(none).unwrap(), "id,customer,qty,at\n");
        for part in ["{\"id\":1,\"qty\":5}", "{\"n\":1}"] {
            assert!(run.stdout.contains(part), "{part} is not in {}", run.stdout);
        }
        let printed: Vec<&str> = run.stdout.lines().filter(|line| !line.starts_with('{')).collect();
        assert_eq!(printed[0], "2.5\t2\t2024-01-01T00:00:00Z\tnil\tend", "{}", run.stdout);
        assert_eq!(printed[1..4], ["9", "bob", "8"], "{}", run.stdout);
        assert!(printed[4].contains("too many"), "{}", run.stdout);
        assert_eq!(printed[5], "nil", "{}", run.stdout);
    });
}

#[test]
fn a_lag_keeps_its_default_in_a_window() {
    let run = hawk(
        &["from { { id = 1 }, { id = 2 } }:select { was = lag('id', 1, -1):window { order = 'id' } }"],
        "",
    );
    assert_eq!(run.stdout, "{\"was\":-1}\n{\"was\":1}\n", "{}", run.stderr);
}

#[test]
fn a_remote_stream_gives_what_the_server_s_own_does() {
    let steps = [
        "",
        ":where(|qty > 5 or id == 2|):select { 'id', 'qty' }",
        ":where(|r => r.customer == 'ann'|)",
        ":where(function(r) return r.id > 1 end)",
        ":where 'id >= 2'",
        ":between(|id == 2|, |id == 3|)",
        ":select { 'customer', -1, 1, double = |id * 2| }",
        ":select { matching('^c'):as 'the_{}', matching '^i' }",
        ":sort { desc 'customer', nulls_first 'qty' }",
        ":sort { desc(|id % 2|), desc(nulls_first 'qty'), 'id' }",
        ":select { 'customer', sum 'qty', n = count(), big = count():where(|id > 1|), p = percentile('id', 0.25) }",
        ":select { median 'id', names = string_agg('customer', '; \"'), all = collect 'id', count_distinct 'customer', any(|id > 2|) }",
        ":select { 'id', row_number(), lag('id', 2, -1), lead 'qty', first_value 'id', nth_value('id', -1) }",
        ":select { 'id', rank():window { order = { desc 'customer' }, by = 'id' }, ntile(2) }",
        ":select { 'id', sum('id'):over 'customer', near = avg('id'):window { order = 'id', preceding = 1, following = 1 } }",
        ":select { 'id', sum('id'):window { order = 'id', preceding = { 2, 1 } }, max('id'):window { order = 'id', following = { 1, unbounded } } }",
        ":select { 'id', sum('id'):window { order = 'id', unit = 'range', preceding = 1.5, exclude = 'current' } }",
        ":select { 'id', last_value('qty'):window { order = 'id', ignore_nulls = true }, count():where 'id > 1':window { unit = 'groups', order = 'customer' } }",
        ":update { qty = |id + 0.5| }",
        ":map(function(r, state, emit) emit { id = r.id } return r end)",
        ":match(|id == 1|) { 'id' } (|id > 2|) { 'id', 'qty' } { 'customer' }",
        ":drop { 'at', 2 }",
        ":skip(1):head(1)",
        ":tail(2)",
        ":stop(|id == 3|)",
        ":distinct { 'customer' }",
        ":expect { 'id', 'customer', 'qty', 'at' }",
        ":insert { { id = 9, customer = 'new', at = timestamp '2024-03-01T00:00:00Z' } }",
        ":join(orders:rows():select { 'id', other = 'customer' }, 'id')",
        ":left_join(orders:rows():where(|id < 3|):select { n = 'qty', note = 'customer' }, { id = 'n' })",
        ":concat(orders:rows():head(1)):union(orders:rows())",
        ":select { 'customer', sum 'qty' }:rollup()",
        ":summarize()",
        ":finish(function(_, emit) emit { id = 0 } end)",
    ];
    peers("peer_steps", |address| {
        let out = dir("peer_steps_out");
        for (at, step) in steps.iter().enumerate() {
            let (here, there) = (
                out.join(format!("{at}.here.json")),
                out.join(format!("{at}.there.json")),
            );
            let run = peer(
                address,
                &format!(
                    "orders:rows(){step}:write({:?})\nshop:run(function() return orders:rows(){step} end):write({:?})",
                    here, there
                ),
            );
            assert!(run.success, "{step}: {}", run.stderr);
            let (here, there) = (
                std::fs::read_to_string(here).unwrap(),
                std::fs::read_to_string(there).unwrap(),
            );
            assert!(!there.is_empty(), "{step}");
            assert_eq!(here, there, "{step}");
        }
    });
}

#[test]
fn a_remote_stream_is_used_as_a_stream_is() {
    peers("peer_streams", |address| {
        let run = peer(
            address,
            r#"
            local least, who, since = 5, "ann", timestamp("2024-01-01T00:00:00Z")
            local anns = orders:rows():where(|customer == who and qty >= least|)
            anns:select { "id" }:write()
            least = least
            for _, n in ipairs { 1, 2 } do
                orders:rows():where(function(r) return r.id == n end):each(|r => print("each", r.customer)|)
            end
            orders:rows():reduce(1000, |sum, r => sum + r.id|):write()
            from { { id = 3, note = "here" } }:join(orders:rows(), "id"):select { "note", "customer" }:write()
            from { { id = 8 } }:concat(orders:rows():select { "id" }):select { total = sum "id" }:write()
            print("insert", orders:upsert(orders:rows():where(|id == 1|):update { id = |id + 10| }))
            print("get", orders:get(11).customer)
            local later = shop:pipelined()
            local coming = later:table("orders"):rows():head(1):snapshot()
            coming:wait():select { first = "id" }:write()
            print("plan", (orders:rows():where(|id == 1|):explain()))
            "#,
        );
        assert!(run.success, "{}", run.stderr);
        for part in [
            "{\"id\":1}\n{\"id\":3}",
            "each\tann\neach\tbob",
            "[1006]\n",
            "{\"note\":\"here\",\"customer\":\"ann\"}",
            "{\"total\":14}",
            "insert\t1",
            "get\tann",
            "{\"first\":1}",
            "plan\t",
        ] {
            assert!(run.stdout.contains(part), "{part} is not in {}", run.stdout);
        }
        // A program may be a remote stream alone.
        assert_eq!(
            peer(address, "return orders:rows():select { n = count() }").stdout,
            "{\"n\":4}\n"
        );
        for (program, expected) in [
            (
                "orders:rows():join(from { { id = 1 } }, 'id')",
                "join: the other stream is of this program",
            ),
            (
                "orders:rows():where(print)",
                "where: expected text, or a function written as",
            ),
            (
                "orders:rows():update(|qty = 2|)",
                "update: a lambda that assigns cannot be sent",
            ),
            (
                "local n = 0; orders:rows():where(function(r) n = n + 1 return true end)",
                "where: a function assigns the local `n`",
            ),
            (
                "local t = {}; orders:rows():where(|t[id]|)",
                "where: the local `t` holds a table",
            ),
            (
                "orders:rows():select { matching(|n => true|) }",
                "select: matching() with a function",
            ),
            ("return orders:rows():sort { 'none' }", "none"),
            ("orders:rows():wher(|id|)", "wher"),
        ] {
            let run = peer(address, program);
            assert!(
                !run.success && run.stderr.contains(expected),
                "{program}: {}",
                run.stderr
            );
        }
    });
}

/// A hawk that runs until it is dropped.
struct Running {
    child: std::process::Child,
    /// The lines of its standard output and its standard error as they come.
    lines: std::sync::mpsc::Receiver<String>,
}

impl Running {
    fn start(dir: &Path, name: &str, program: &str) -> Running {
        use std::io::{BufRead, BufReader, Read};
        let mut child = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .args(["-f", &file(dir, name, program)])
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (sender, lines) = std::sync::mpsc::channel();
        let outputs: [Box<dyn Read + Send>; 2] = [
            Box::new(child.stdout.take().unwrap()),
            Box::new(child.stderr.take().unwrap()),
        ];
        for output in outputs {
            let sender = sender.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(output).lines().map_while(Result::ok) {
                    let _ = sender.send(line);
                }
            });
        }
        Running { child, lines }
    }

    /// The first line from now on that contains `part`.
    fn line(&self, part: &str) -> String {
        let mut seen = Vec::new();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if line.contains(part) => return line,
                Ok(line) => seen.push(line),
                Err(_) => panic!("no line has {part:?}, after {seen:#?}"),
            }
        }
    }

    /// Asks it to stop, as Ctrl-C does, and waits until it has.
    fn stop(mut self) {
        let pid = self.child.id().to_string();
        Command::new("kill").args(["-TERM", &pid]).status().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A server of the store `name` in `dir`, which keeps its log, at `address`.
fn kept(dir: &Path, name: &str, address: &str, options: &str) -> (Running, String) {
    let program = format!(
        r#"
        local shop = store("{name}", {{ keep = "1h"{options} }})
        shop:table("orders", schema({{ id = types.integer, qty = types.integer }}, {{ key = "id" }}))
        shop:table("other", schema({{ id = types.integer }}, {{ key = "id" }}))
        serve("hawk://{address}"):store("shop", shop)
        "#
    );
    let running = Running::start(dir, &format!("{name}.lua"), &program);
    let line = running.line("serving hawk://");
    let address = line.rsplit("hawk://").next().unwrap().to_string();
    (running, address)
}

/// Runs `program` with `HAWK_CRASH` set to `crash`, and gives whether it ended there.
fn crashed(dir: &Path, program: &str, crash: &str) -> bool {
    let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .arg(program)
        .current_dir(dir)
        .env("HAWK_CRASH", crash)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    output.status.code() == Some(70)
}

/// What a follower that keeps totals of `lines` by `sku` in `olap` declares and runs.
const TOTALS: &str = r#"
    olap = store("olap")
    totals = olap:table("totals", schema({ sku = types.text, qty = types.integer, n = types.integer }, { key = "sku" }))
    function apply(tx)
        tx:rows { table = "lines" }:each(function(row)
            local was = totals:get(row.sku) or { qty = 0, n = 0 }
            totals:upsert { sku = row.sku, qty = was.qty + row.qty * row.sign, n = was.n + row.sign }
        end)
    end
    function report()
        local qty, n = 0, 0
        totals:rows():each(function(row) qty, n = qty + row.qty, n + row.n end)
        print(qty, n)
    end
"#;

#[test]
fn a_follower_into_a_store_applies_each_transaction_once_through_crashes() {
    let dir = dir("follow_into");
    let source = "shop = store('shop', { keep = '1d' })\n\
                  lines = shop:table('lines', schema({ id = types.integer, sku = types.text, qty = types.integer }, { key = 'id' }))\n";
    let run = |program: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .arg(format!("{source}{TOTALS}{program}"))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        String::from_utf8(output.stdout).unwrap()
    };
    let follow = "shop:reader('olap'):follow(apply, { into = olap, tables = { 'lines' } }) report()";
    let truth = "local qty, n = 0, 0 lines:rows():each(function(row) qty, n = qty + row.qty, n + 1 end) print(qty, n)";
    run("shop:transaction(function() for i = 1, 30 do lines:insert { id = i, sku = 's' .. i % 3, qty = i } end end)");
    // A crash in the commit of the base leaves no position, so the base is taken again.
    assert!(crashed(&dir, &format!("{source}{TOTALS}{follow}"), "applying:1"));
    assert_eq!(run(follow), "465\t30\n");
    assert_eq!(run(truth), "465\t30\n");
    // A crash before or after the commit of a later transaction into olap neither loses
    // it nor gives it twice, whatever the source's own position of the reader says.
    for crash in ["applying:2", "applied:2", "applied:1"] {
        run("lines:update { id = 1, qty = 100 } lines:delete(2) lines:insert { id = 100 + shop:lsn(), sku = 's9', qty = 5 }");
        assert!(crashed(&dir, &format!("{source}{TOTALS}{follow}"), crash), "{crash}");
        assert_eq!(run(follow), run(truth), "{crash}");
    }
    // Once followed, a commit of the source is applied as it is made.
    let live = run(&format!(
        "{follow} lines:insert {{ id = 1000, sku = 's0', qty = 1 }} report()"
    ));
    let lines: Vec<_> = live.lines().collect();
    assert_eq!(lines[1], run(truth).trim_end());
    // olap keeps what each follower has applied, and of which store.
    let positions =
        run("local p = olap:positions() print(#p, p[1].reader, p[1].lsn == shop:lsn(), #p[1].store, p[1].at ~= nil)");
    assert_eq!(positions, "1\tolap\ttrue\t32\ttrue\n");
    assert_eq!(run("print(#shop:positions())"), "0\n");
    // The position names the store it is of.
    let other = "other = store('other', { keep = '1d' }) other:table('lines', schema({ id = types.integer, sku = types.text, qty = types.integer }, { key = 'id' }))\n\
                 other:reader('olap'):follow(apply, { into = olap, tables = { 'lines' } })";
    let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .arg(format!("{source}{TOTALS}{other}"))
        .current_dir(&dir)
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("has applied the transactions of the store"), "{stderr}");
    for (options, expected) in [
        (
            "{ tables = { 'lines' } }",
            "follow: tables names what the base of a follower with into holds",
        ),
        ("{ into = 1 }", "follow: into is a store"),
        (
            "{ into = olap, tables = 'lines' }",
            "follow: tables is a list of names of tables",
        ),
        (
            "{ into = olap, tables = { 'nope' } }",
            "the store has no table called \"nope\"",
        ),
        (
            "{ intoo = olap }",
            "follow: no option is called \"intoo\"; there are into and tables",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .arg(format!("{source}{TOTALS}shop:reader('fresh'):follow(apply, {options})"))
            .current_dir(&dir)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(expected), "{options}: {stderr}");
    }
}

#[test]
fn a_star_keeps_its_fact_and_dimensions_from_the_source_through_runs_and_a_migration() {
    let dir = dir("star");
    let run = |program: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .arg(program)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let (stdout, stderr) = (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        );
        (output.status.success(), stdout, stderr)
    };
    let ok = |program: &str| {
        let (success, stdout, stderr) = run(program);
        assert!(success, "{stderr}");
        stdout
    };
    let lines = |version: &str| {
        let note = match version {
            "2" => ", note = types.optional(types.text) }, { key = \"id\" }), { migrate = true })",
            _ => " }, { key = \"id\" }))",
        };
        format!(
            "shop = store('shop', {{ keep = '7d' }})\n\
             customers = shop:table('customers', schema({{ id = types.integer, name = types.text, city = types.text }}, {{ key = 'id' }}))\n\
             lines = shop:table('order_lines', schema({{ id = types.integer, at = types.timestamp, customer_id = types.integer, qty = types.integer, price = types.decimal{note}\n"
        )
    };
    let star = |extra: &str| {
        format!(
            r#"olap = store("olap")
            sales = star(olap, {{
              name = "sales",
              from = shop,
              fact = {{
                table = "order_lines",
                order = "at",
                keys = {{ customer = "customer_id", day = |date(at)| }},
                measures = {{ qty = sum("qty"), amount = sum(|qty * price|), lines = count() }},
              }},
              dimensions = {{
                customer = {{ table = "customers", key = "id", columns = {{ "name", "city" }} }},
                day = {{ calendar = {{ from = "2026-01-01", to = "2026-12-31" }} }},
              }},
            }})
            {extra}
            sales:rows():each(function(r)
              print(r.id, r.customer, r.day, r.qty, r.amount, r.customer_name, r.customer_city, r.day_quarter, r.day_weekday)
            end)
            local function count(t) local n = 0 t:rows():each(function() n = n + 1 end) return n end
            print(#sales.facts, count(sales.dimensions.customer), count(sales.dimensions.day))"#
        )
    };
    // The base, then commits after it, with a fact whose customer is not there yet.
    let first = ok(&format!(
        "{}customers:upsert {{ {{ id = 1, name = 'ann', city = 'leeds' }}, {{ id = 2, name = 'bob', city = 'york' }} }}\n\
         lines:upsert {{ id = 1, at = timestamp('2026-12-01T10:00:00Z'), customer_id = 1, qty = 2, price = decimal('1.50') }}\n{}",
        lines("1"),
        star(
            "lines:upsert { id = 2, at = timestamp('2026-12-05T10:00:00Z'), customer_id = 3, qty = 1, price = decimal('4.00') }\n\
             lines:update { id = 1, qty = 5 }"
        )
    ));
    assert_eq!(
        first,
        "1\t1\t2026-12-01\t5\t7.50\tann\tleeds\t4\t2\n\
         2\t3\t2026-12-05\t1\t4.00\tnil\tnil\t4\t6\n\
         2\t2\t365\n"
    );
    // The position holds, so a commit made while the star was not running is applied
    // once, as is the customer who arrives late.
    ok(&format!(
        "{}lines:delete(1)\ncustomers:upsert {{ id = 3, name = 'cy', city = 'hull' }}",
        lines("1")
    ));
    assert_eq!(
        ok(&format!("{}{}", lines("1"), star(""))),
        "2\t3\t2026-12-05\t1\t4.00\tcy\thull\t4\t6\n1\t3\t365\n"
    );
    // A migration of the source rebuilds the fact from the rows that follow it.
    ok(&format!(
        "{}lines:upsert {{ id = 7, at = timestamp('2026-12-03T10:00:00Z'), customer_id = 2, qty = 3, price = decimal('2.00'), note = 'x' }}",
        lines("2")
    ));
    assert_eq!(
        ok(&format!("shop = store('shop', {{ keep = '7d' }})\n{}", star(""))),
        "7\t2\t2026-12-03\t3\t6.00\tbob\tyork\t4\t4\n2\t3\t2026-12-05\t1\t4.00\tcy\thull\t4\t6\n2\t3\t365\n"
    );
    // A definition that does not fit the source fails before anything is declared.
    let failed = |change: (&str, &str)| {
        let program = format!("shop = store('shop', {{ keep = '7d' }})\n{}", star("")).replace(change.0, change.1);
        let (success, _, stderr) = run(&program);
        assert!(!success, "{program}");
        stderr.lines().next().unwrap_or_default().to_string()
    };
    assert_eq!(
        failed(("table = \"order_lines\"", "table = \"lines\"")),
        "hawk: runtime error: star: fact: the store from has no table called \"lines\""
    );
    assert_eq!(
        failed(("customer = \"customer_id\"", "customer = \"customer\"")),
        "hawk: runtime error: star: fact: the key customer names customer, which \"order_lines\" has no field called"
    );
    assert_eq!(
        failed(("customer = \"customer_id\", ", "")),
        "hawk: runtime error: star: dimension customer: the fact has no key that names it"
    );
    assert_eq!(
        failed(("key = \"id\", columns", "key = \"name\", columns")),
        "hawk: runtime error: star: dimension customer: the key of \"customers\" is id, which a dimension's key has to be, and has to be one field"
    );
    assert_eq!(
        failed(("qty = sum(\"qty\")", "qty = sum(\"qty\"):where |qty > 1|")),
        "hawk: runtime error: star: fact: the measure qty is a plain aggregate of the source's fields, e.g. sum(\"qty\") or sum(|qty * price|)"
    );
    assert_eq!(
        failed(("customer = \"customer_id\"", "customer = \"at\"")),
        "hawk: runtime error: star: fact: the key customer is at, of timestamp, which cannot equal the dimension's key, of integer"
    );
}

#[test]
fn a_dimension_with_history_keeps_each_version_and_a_fact_takes_the_one_of_its_time() {
    let dir = dir("star_history");
    let run = |program: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .arg(program)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let (stdout, stderr) = (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        );
        (output.status.success(), stdout, stderr)
    };
    let ok = |program: &str| {
        let (success, stdout, stderr) = run(program);
        assert!(success, "{stderr}");
        stdout
    };
    let source = "shop = store('shop', { keep = '7d' })\n\
                  products = shop:table('products', schema({ sku = types.text, name = types.text, category = types.text }, { key = 'sku' }))\n\
                  lines = shop:table('order_lines', schema({ id = types.integer, at = types.timestamp, sku = types.text, qty = types.integer }, { key = 'id' }))\n";
    let star = r#"olap = store("olap")
        sales = star(olap, {
          name = "sales", from = shop,
          fact = { table = "order_lines", order = "at", keys = { product = "sku" }, measures = { qty = sum("qty") } },
          dimensions = { product = { table = "products", columns = { "name", "category" }, history = true } },
        })
        sales.dimensions.product:rows():each(function(v)
          print(v.sku, v.version, v.valid_from == nil, v.valid_to == nil, v.name, v.category)
        end)
        sales:rows():each(function(r) print(r.id, r.product, r.product_name, r.product_category) end)"#;
    ok(&format!(
        "{source}products:upsert {{ {{ sku = 'pen', name = 'Pen', category = 'office' }}, {{ sku = 'ink', name = 'Ink', category = 'office' }} }}\n\
         lines:upsert {{ {{ id = 1, at = timestamp('2000-01-01T00:00:00Z'), sku = 'pen', qty = 1 }}, {{ id = 2, at = timestamp('2000-01-01T00:00:00Z'), sku = 'cap', qty = 1 }} }}"
    ));
    // The base gives each key its first version, valid from the beginning of time.
    assert_eq!(
        ok(&format!("{source}{star}")),
        "ink\t1\ttrue\ttrue\tInk\toffice\npen\t1\ttrue\ttrue\tPen\toffice\n1\tpen\tPen\toffice\n2\tcap\tnil\tnil\n"
    );
    // A change to a chosen column closes the version and starts the next, a change to
    // none does not, a delete closes the version, and the key's return starts another.
    // The changes made as the star runs are applied as those made while it was not.
    ok(&format!(
        "{source}products:update {{ sku = 'pen', category = 'school' }}\n\
         products:update {{ sku = 'pen', name = 'Pen' }}\n\
         lines:upsert {{ id = 3, at = timestamp('2099-01-01T00:00:00Z'), sku = 'pen', qty = 1 }}"
    ));
    assert_eq!(
        ok(&format!(
            "{source}{star}\nproducts:delete('ink')\nproducts:upsert {{ sku = 'ink', name = 'Ink 2', category = 'art' }}\n\
             products:upsert {{ sku = 'cap', name = 'Cap', category = 'art' }}\n\
             lines:upsert {{ id = 4, at = timestamp('2099-01-01T00:00:00Z'), sku = 'ink', qty = 1 }}\n\
             print('--')\n\
             sales.dimensions.product:rows():each(function(v)\n\
               print(v.sku, v.version, v.valid_from == nil, v.valid_to == nil, v.name, v.category)\n\
             end)\n\
             sales:rows():each(function(r) print(r.id, r.product, r.product_name, r.product_category) end)"
        )),
        "ink\t1\ttrue\ttrue\tInk\toffice\n\
         pen\t1\ttrue\tfalse\tPen\toffice\n\
         pen\t2\tfalse\ttrue\tPen\tschool\n\
         1\tpen\tPen\toffice\n2\tcap\tnil\tnil\n3\tpen\tPen\tschool\n\
         --\n\
         pen\t1\ttrue\tfalse\tPen\toffice\n\
         pen\t2\tfalse\ttrue\tPen\tschool\n\
         ink\t1\ttrue\tfalse\tInk\toffice\n\
         ink\t2\tfalse\ttrue\tInk 2\tart\n\
         cap\t1\ttrue\ttrue\tCap\tart\n\
         1\tpen\tPen\toffice\n2\tcap\tCap\tart\n3\tpen\tPen\tschool\n4\tink\tInk 2\tart\n"
    );
    // A dimension with history needs the fact's order to be a timestamp.
    let (success, _, stderr) = run(&format!("{source}{}", star.replace("order = \"at\", ", "")));
    assert!(!success);
    assert_eq!(
        stderr.lines().next().unwrap_or_default(),
        "hawk: runtime error: star: dimension product: a dimension with history needs the fact's order to be a timestamp, by which a fact takes a version"
    );
}

#[test]
fn a_star_query_gives_the_measures_by_its_levels() {
    let program = r#"
        shop = store(nil, { keep = "1d" })
        customers = shop:table("customers", schema({ id = types.integer, city = types.text }, { key = "id" }))
        lines = shop:table("order_lines", schema({ id = types.integer, at = types.timestamp, customer_id = types.integer, qty = types.integer, price = types.decimal }, { key = "id" }))
        customers:insert { { id = 1, city = "leeds" }, { id = 2, city = "york" } }
        sales = star(store(), {
          name = "sales", from = shop,
          fact = {
            table = "order_lines", order = "at",
            keys = { customer = "customer_id", day = |date(at)| },
            measures = { qty = sum("qty"), amount = sum(|qty * price|), lines = count(), most = max("qty") },
          },
          dimensions = {
            customer = { table = "customers", columns = { "city" } },
            day = { calendar = { from = "2025-01-01", to = "2026-12-31" } },
          },
        })
        lines:insert {
          { id = 1, at = timestamp("2025-03-01T10:00:00Z"), customer_id = 1, qty = 2, price = decimal("1.50") },
          { id = 2, at = timestamp("2026-03-01T10:00:00Z"), customer_id = 1, qty = 1, price = decimal("4.00") },
          { id = 3, at = timestamp("2026-04-01T10:00:00Z"), customer_id = 2, qty = 5, price = decimal("1.00") },
          { id = 4, at = timestamp("2026-07-01T10:00:00Z"), customer_id = 9, qty = 3, price = decimal("2.00") },
        }
        local function show(stream)
          stream:each(function(r)
            local cells = {}
            for _, name in ipairs { "customer.city", "day.year", "day.quarter", "customer", "qty", "amount", "lines", "most" } do
              if r[name] ~= nil then cells[#cells + 1] = name .. "=" .. tostring(r[name]) end
            end
            print(table.concat(cells, " "))
          end)
          print("--")
        end
        show(sales:query { rows = { "customer.city" }, columns = { "day.year" }, measures = { "qty", "amount", "lines" } })
        show(sales:query { rows = { "day.quarter" }, measures = { "most" }, where = { "day.year" = 2026, "customer.city" = { "leeds", "york" } } })
        show(sales:query { rows = { "customer" }, measures = { "lines" } })
        show(sales:query { measures = { "qty" } })
        for _, spec in ipairs {
          { rows = { "shop.city" }, measures = { "qty" } },
          { rows = { "customer.name" }, measures = { "qty" } },
          { measures = { "price" } },
          { rows = { "customer.city" } },
          { rows = { "customer.city" }, measures = { "qty" }, having = {} },
        } do
          local ok, message = pcall(sales.query, sales, spec)
          print(message)
        end
    "#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "customer.city=leeds day.year=2025 qty=2 amount=3.00 lines=1\n\
         customer.city=leeds day.year=2026 qty=1 amount=4.00 lines=1\n\
         customer.city=york day.year=2026 qty=5 amount=5.00 lines=1\n\
         day.year=2026 qty=3 amount=6.00 lines=1\n\
         --\n\
         day.quarter=1 most=1\n\
         day.quarter=2 most=5\n\
         --\n\
         customer=1 lines=2\n\
         customer=2 lines=1\n\
         customer=9 lines=1\n\
         --\n\
         qty=11\n\
         --\n\
         sales: query: no dimension is called shop\n\
         sales: query: the dimension customer has no column called name\n\
         sales: query: no measure is called price\n\
         sales: query: name a measure, e.g. measures = { \"qty\" }\n\
         sales: query: no option is called \"having\"; there are rows, columns, measures and where\n"
    );
}

/// The texts of the elements called `name` in `xml`, in order.
fn elements(xml: &str, name: &str) -> Vec<String> {
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find(&open) {
        rest = &rest[at + open.len()..];
        if !rest.starts_with(['>', ' ']) {
            continue;
        }
        let start = rest.find('>').unwrap() + 1;
        if rest[..start].ends_with("/>") {
            continue;
        }
        let end = rest.find(&close).unwrap();
        found.push(rest[start..end].replace("&amp;", "&"));
        rest = &rest[end..];
    }
    found
}

#[test]
fn a_star_is_served_over_xmla_to_olap_clients() {
    let program = r#"
        shop = store(nil, { keep = "1d" })
        customers = shop:table("customers", schema({ id = types.integer, city = types.text }, { key = "id" }))
        lines = shop:table("order_lines", schema({ id = types.integer, at = types.timestamp, customer_id = types.integer, qty = types.integer, price = types.decimal }, { key = "id" }))
        customers:insert { { id = 1, city = "leeds" }, { id = 2, city = "york" } }
        sales = star(store(), {
          name = "sales", from = shop,
          fact = {
            table = "order_lines", order = "at",
            keys = { customer = "customer_id", day = |date(at)| },
            measures = { qty = sum("qty"), amount = sum(|qty * price|), lines = count() },
          },
          dimensions = {
            customer = { table = "customers", columns = { "city" } },
            day = { calendar = { from = "2025-01-01", to = "2026-12-31" } },
          },
        })
        lines:insert {
          { id = 1, at = timestamp("2025-03-01T10:00:00Z"), customer_id = 1, qty = 2, price = decimal("1.50") },
          { id = 2, at = timestamp("2026-03-01T10:00:00Z"), customer_id = 1, qty = 1, price = decimal("4.00") },
          { id = 3, at = timestamp("2026-04-01T10:00:00Z"), customer_id = 2, qty = 5, price = decimal("1.00") },
          { id = 4, at = timestamp("2026-07-01T10:00:00Z"), customer_id = 9, qty = 3, price = decimal("2.00") },
        }
        serve("http://127.0.0.1:0"):xmla("/xmla", { sales }, { catalog = "shop" })
    "#;
    let run = serving("serve_xmla", program, |address| {
        let post = |header: &str, method: &str| {
            let body = format!(
                r#"<?xml version="1.0"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Header>{header}</soap:Header><soap:Body>{method}</soap:Body></soap:Envelope>"#
            );
            request(address, "POST /xmla HTTP/1.1\r\ncontent-type: text/xml", &body)
        };
        let discover = |kind: &str, restrictions: &str| {
            let method = format!(
                r#"<Discover xmlns="urn:schemas-microsoft-com:xml-analysis"><RequestType>{kind}</RequestType><Restrictions><RestrictionList>{restrictions}</RestrictionList></Restrictions><Properties><PropertyList><Catalog>shop</Catalog></PropertyList></Properties></Discover>"#
            );
            post("", &method)
        };
        let execute = |statement: &str| {
            let method = format!(
                r#"<Execute xmlns="urn:schemas-microsoft-com:xml-analysis"><Command><Statement>{statement}</Statement></Command><Properties><PropertyList><Catalog>shop</Catalog></PropertyList></Properties></Execute>"#
            );
            post(
                r#"<Session xmlns="urn:schemas-microsoft-com:xml-analysis" SessionId="S1"/>"#,
                &method,
            )
        };
        let (status, headers, body) = post(
            r#"<BeginSession xmlns="urn:schemas-microsoft-com:xml-analysis"/>"#,
            r#"<Discover xmlns="urn:schemas-microsoft-com:xml-analysis"><RequestType>MDSCHEMA_CUBES</RequestType><Restrictions/><Properties/></Discover>"#,
        );
        assert_eq!(status, 200, "{body}");
        assert!(headers.contains("content-type: text/xml"), "{headers}");
        assert!(body.contains("SessionId=\""), "{body}");
        assert_eq!(elements(&body, "CUBE_NAME"), ["sales"]);
        assert_eq!(elements(&body, "CATALOG_NAME"), ["shop"]);
        let (_, _, body) = discover("MDSCHEMA_MEASURES", "<CUBE_NAME>sales</CUBE_NAME>");
        assert_eq!(
            elements(&body, "MEASURE_UNIQUE_NAME"),
            ["[Measures].[qty]", "[Measures].[amount]", "[Measures].[lines]"]
        );
        assert_eq!(elements(&body, "MEASURE_AGGREGATOR"), ["1", "1", "2"]);
        let (_, _, body) = discover(
            "MDSCHEMA_HIERARCHIES",
            "<DIMENSION_UNIQUE_NAME>[customer]</DIMENSION_UNIQUE_NAME>",
        );
        assert_eq!(
            elements(&body, "HIERARCHY_UNIQUE_NAME"),
            ["[customer].[id]", "[customer].[city]"]
        );
        assert_eq!(elements(&body, "HIERARCHY_CARDINALITY"), ["3", "3"]);
        let (_, _, body) = discover(
            "MDSCHEMA_HIERARCHIES",
            "<DIMENSION_UNIQUE_NAME>[day]</DIMENSION_UNIQUE_NAME>",
        );
        assert_eq!(elements(&body, "HIERARCHY_ORDINAL")[0], "3");
        let (_, _, body) = discover("MDSCHEMA_DIMENSIONS", "<CUBE_NAME>sales</CUBE_NAME>");
        assert_eq!(elements(&body, "DIMENSION_CARDINALITY")[..2], ["3", "3"]);
        let (_, _, body) = discover("MDSCHEMA_MEASUREGROUP_DIMENSIONS", "<CUBE_NAME>sales</CUBE_NAME>");
        assert_eq!(
            elements(&body, "DIMENSION_GRANULARITY"),
            ["[customer].[id]", "[day].[date]"]
        );
        // Excel binds the columns of a rowset with no rows by name.
        let (_, _, body) = discover("MDSCHEMA_SETS", "<CUBE_NAME>sales</CUBE_NAME>");
        assert!(body.contains(r#"name="SET_DISPLAY_FOLDER""#), "{body}");
        let (_, _, body) = discover(
            "MDSCHEMA_MEMBERS",
            "<HIERARCHY_UNIQUE_NAME>[customer].[city]</HIERARCHY_UNIQUE_NAME>",
        );
        assert_eq!(
            elements(&body, "MEMBER_UNIQUE_NAME"),
            [
                "[customer].[city].[All]",
                "[customer].[city].&[leeds]",
                "[customer].[city].&[york]"
            ]
        );
        let (_, _, body) = discover(
            "MDSCHEMA_MEMBERS",
            "<MEMBER_UNIQUE_NAME>[customer].[city].&amp;[york]</MEMBER_UNIQUE_NAME><TREE_OP>4</TREE_OP>",
        );
        assert_eq!(elements(&body, "MEMBER_UNIQUE_NAME"), ["[customer].[city].[All]"]);
        // What Excel sends when a field is dragged onto a pivot table's rows with a filter.
        let (status, _, body) = execute(
            "SELECT NON EMPTY Hierarchize({DrilldownLevel({[customer].[city].[All]},,,INCLUDE_CALC_MEMBERS)}) \
             DIMENSION PROPERTIES PARENT_UNIQUE_NAME,HIERARCHY_UNIQUE_NAME ON COLUMNS \
             FROM (SELECT ({[day].[year].&amp;[2026]}) ON COLUMNS FROM [sales]) \
             WHERE ([Measures].[qty]) CELL PROPERTIES VALUE, FORMAT_STRING, LANGUAGE",
        );
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("SessionId=\"S1\""), "{body}");
        assert_eq!(
            elements(&body, "UName")[..4],
            [
                "[customer].[city].[All]",
                "[customer].[city].&[leeds]",
                "[customer].[city].&[york]",
                "[customer].[city].[Unknown]"
            ]
        );
        assert_eq!(elements(&body, "DisplayInfo")[..4], ["65539", "0", "131072", "131072"]);
        assert_eq!(elements(&body, "Value"), ["9", "1", "5", "3"]);
        assert!(body.contains(r#"<Value name="VALUE"/>"#), "{body}");
        let (_, _, body) = execute(
            "SELECT {[Measures].[qty], [Measures].[amount]} ON 0, \
             NON EMPTY [day].[year].[year].Members * [customer].[city].[city].Members ON 1 FROM [sales]",
        );
        assert_eq!(
            elements(&body, "Caption")[..8],
            ["qty", "amount", "2025", "leeds", "2026", "leeds", "2026", "york"]
        );
        assert_eq!(elements(&body, "Caption")[8..10], ["2026", "Unknown"]);
        assert_eq!(
            elements(&body, "Value"),
            ["2", "3.00", "1", "4.00", "5", "5.00", "3", "6.00"]
        );
        let refused = |statement: &str, message: &str| {
            let (status, _, body) = execute(statement);
            assert_eq!(status, 500, "{body}");
            assert!(elements(&body, "faultstring")[0].contains(message), "{body}");
        };
        refused(
            "SELECT TopCount([customer].[city].Members, 2) ON 0 FROM [sales]",
            "the MDX function TOPCOUNT is not supported yet",
        );
        refused(
            "SELECT [shop].[city].Members ON 0 FROM [sales]",
            "the cube has no dimension called shop",
        );
        refused("SELECT {} ON 0 FROM [orders]", "there is no cube called orders");
        let (status, _, body) = discover("MDSCHEMA_NOTHING", "");
        assert_eq!(status, 500);
        assert_eq!(
            elements(&body, "faultstring"),
            ["hawk has no rowset called MDSCHEMA_NOTHING"]
        );
        let (status, _, body) = request(address, "POST /xmla HTTP/1.1\r\ncontent-type: text/xml", "<Envelope>");
        assert_eq!(status, 500);
        assert!(elements(&body, "faultstring")[0].contains("not closed"), "{body}");
    });
    assert!(run.success, "{}", run.stderr);
}

#[test]
fn readers_of_the_log_are_given_the_rows_of_column_tables() {
    let dir = dir("columns_logged");
    let declare = "olap = store('olap', { keep = '1d' })\n\
                   facts = olap:table('facts', schema({ id = types.integer, at = types.integer, qty = types.integer }, { key = 'id' }), { engine = 'columns', order = 'at' })\n\
                   events = olap:table('events', schema { at = types.integer, name = types.text }, { engine = 'columns' })\n";
    let run = |program: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .arg(format!("{declare}{program}"))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        String::from_utf8(output.stdout).unwrap()
    };
    // A commit gives the rows appended and deleted, as changes and as ledger rows.
    let seen = run(r#"
        olap:on_commit(function(tx)
            for change in tx:changes() do print(change.table, change.op, json.encode(change.key)) end
            local n, qty = 0, 0
            tx:rows { table = "facts" }:each(function(row) n, qty = n + row.sign, qty + row.qty * row.sign end)
            print("ledger", n, qty)
        end)
        facts:append { { id = 1, at = 1, qty = 5 }, { id = 2, at = 2, qty = 7 } }
        facts:upsert { id = 1, at = 1, qty = 6 }
        facts:delete(2)
        events:append { at = 1, name = "x" }
    "#);
    assert_eq!(
        seen.lines().collect::<Vec<_>>(),
        [
            r#"facts	insert	{"id":1}"#,
            r#"facts	insert	{"id":2}"#,
            "ledger\t2\t12",
            r#"facts	delete	{"id":1}"#,
            r#"facts	insert	{"id":1}"#,
            "ledger\t0\t1",
            r#"facts	delete	{"id":2}"#,
            "ledger\t-1\t-7",
            "events\tinsert\t{}",
            "ledger\t0\t0",
        ]
    );
    let logged = run(
        "print(olap:log { tables = { 'facts' } }:select { 'op', qty = |after and after.qty or before.qty| }:write())",
    );
    assert!(
        logged.contains(r#"{"op":"insert","qty":5}"#) && logged.contains(r#"{"op":"delete","qty":7}"#),
        "{logged}"
    );
    // A column table is followed into another store from a base, and then by its changes.
    let follow = r#"
        copy = store("copy")
        sums = copy:table("sums", schema({ id = types.integer, n = types.integer, qty = types.integer }, { key = "id" }))
        olap:reader("copy"):follow(function(tx)
            tx:rows { table = "facts" }:each(function(row)
                local was = sums:get(1) or { n = 0, qty = 0 }
                sums:upsert { id = 1, n = was.n + row.sign, qty = was.qty + row.qty * row.sign }
            end)
        end, { into = copy, tables = { "facts" } })
        local sum = sums:get(1)
        print(sum.n, sum.qty, #facts)
    "#;
    assert_eq!(run(follow), "1\t6\t1\n");
    run("facts:append { { id = 3, at = 3, qty = 10 }, { id = 4, at = 4, qty = 1 } } facts:delete(1)");
    assert_eq!(run(follow), "2\t11\t2\n");
}

#[test]
fn a_remote_follower_into_a_store_starts_from_a_base() {
    let dir = dir("follow_into_remote");
    let (server, address) = kept(&dir, "data", "127.0.0.1:0", "");
    let remote = |program: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .arg(format!(
                "shop = connect('hawk://{address}/shop') orders = shop:table('orders')\n{program}"
            ))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        String::from_utf8(output.stdout).unwrap()
    };
    let olap = r#"
        olap = store("olap")
        sums = olap:table("sums", schema({ id = types.integer, qty = types.integer, n = types.integer }, { key = "id" }))
        function apply(tx)
            tx:rows { table = "orders" }:each(function(row)
                local was = sums:get(1) or { qty = 0, n = 0 }
                sums:upsert { id = 1, qty = was.qty + row.qty * row.sign, n = was.n + row.sign }
            end)
        end
        shop:reader("olap"):follow(apply, { into = olap, tables = { "orders" }, live = false })
        local sum = sums:get(1)
        print(sum.qty, sum.n)
    "#;
    remote("for i = 1, 20 do orders:insert { id = i, qty = i } end");
    assert_eq!(remote(olap), "210\t20\n");
    remote("orders:update { id = 1, qty = 50 } orders:delete(20)");
    assert_eq!(remote(olap), "239\t19\n");
    remote("orders:insert { id = 21, qty = 1 }");
    let program = format!("shop = connect('hawk://{address}/shop') orders = shop:table('orders')\n{olap}");
    assert!(crashed(&dir, &program, "applied:1"));
    remote("orders:insert { id = 22, qty = 2 }");
    assert_eq!(remote(olap), "242\t21\n");
    drop(server);
}

#[test]
fn a_commits_rows_are_a_ledger_whose_signed_sums_are_the_tables() {
    let dir = dir("ledger");
    let data = dir.join("data");
    let data = data.to_str().unwrap();
    let declare = |qty: &str, options: &str| {
        format!(
            "shop = store('{data}', {{ keep = '1d' }})\n\
             lines = shop:table('lines', schema({{ id = types.integer, sku = types.text, qty = {qty} }}, {{ key = 'id' }}), {options})\n\
             other = shop:table('other', schema({{ id = types.integer }}, {{ key = 'id' }}))\n"
        )
    };
    let run = |program: String| {
        let run = hawk(&[&program], "");
        assert!(run.success, "{}", run.stderr);
        run.stdout
    };
    // The signed sums of every commit's rows are those of the table, through inserts,
    // updates, deletes, commits of other tables, and an update that changes nothing.
    let kept = run(declare("types.integer", "{}")
        + r#"
        local n, total, seen = 0, 0, {}
        shop:on_commit(function(tx)
            local rows = tx:rows { table = "lines" }:select { "sku", "sign", worth = |qty * sign| }
            rows:each(function(row) n, total = n + row.sign, total + row.worth end)
            seen[#seen + 1] = tx.lsn
        end)
        shop:transaction(function()
            for i = 1, 5 do lines:insert { id = i, sku = "s" .. i, qty = i * 10 } end
        end)
        lines:update { id = 1, qty = 7 }
        lines:update { id = 2, qty = 20 }
        lines:delete(3)
        other:insert { id = 1 }
        shop:transaction(function() lines:delete(4) lines:insert { id = 6, sku = "s6", qty = 1 } end)
        local count, sum = 0, 0
        lines:rows():each(function(row) count, sum = count + 1, sum + row.qty end)
        print(n, total, count, sum, #seen)
    "#);
    assert_eq!(kept, "4\t78\t4\t78\t6\n");
    // An update is its old row, then its new one.
    let update = run(declare("types.integer", "{}")
        + r#"
        shop:on_commit(function(tx)
            tx:rows { table = "lines" }:each(function(row) print(row.id, row.qty, row.sign) end)
        end)
        lines:update { id = 1, qty = 9 }
    "#);
    assert_eq!(update, "1\t7\t-1\n1\t9\t1\n");
    for (id, (option, expected)) in [
        ("", "rows: name the table, e.g. tx:rows { table = \"orders\" }"),
        ("{ table = 'nope' }", "rows: the store has no table called \"nope\""),
        ("{ table = 1 }", "rows: table is a table's name"),
        (
            "{ tables = 'lines' }",
            "rows: no option is called \"tables\"; there is table",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let program = declare("types.integer", "{}")
            + &format!(
                "shop:on_commit(function(tx) tx:rows({option}) end) other:insert {{ id = {} }}",
                id + 2
            );
        let run = hawk(&[&program], "");
        assert!(
            !run.success && run.stderr.contains(expected),
            "{option}: {}",
            run.stderr
        );
    }
    // A migration logs the rows again as inserts, with nothing to say the old ones went.
    run(declare("types.text", "{ migrate = true }"));
    let follow = declare("types.text", "{}") + "shop:reader('r'):follow(function(tx) tx:rows { table = 'lines' } end)";
    let refused = hawk(&[&follow], "");
    assert!(
        !refused.success
            && refused
                .stderr
                .contains("rows: the commit migrated \"lines\", which a ledger cannot follow"),
        "{}",
        refused.stderr
    );
}

#[test]
fn a_remote_reader_gives_the_transactions_after_its_position() {
    let dir = dir("follow_once");
    let (server, address) = kept(&dir, "data", "127.0.0.1:0", ", segment = \"1KB\"");
    let run = |program: &str| {
        let run = hawk(
            &[&format!(
                "shop = connect('hawk://{address}/shop'); orders = shop:table('orders')\n{program}"
            )],
            "",
        );
        assert!(run.success, "{}", run.stderr);
        run.stdout
    };
    let follow = r#"
        local reader, count, sum = shop:reader("billing"), 0, 0
        reader:follow(function(tx)
            for change in tx:changes { table = "orders" } do
                if change.op == "schema" then goto next end
                count, sum = count + 1, sum + (change.after and change.after.qty or -change.before.qty)
                ::next::
            end
        end, { live = false })
        print(count, sum, reader:lsn())
    "#;
    run("for i = 1, 100 do orders:insert { id = i, qty = i } end");
    let first = run(follow);
    assert!(first.starts_with("100\t5050\t"), "{first}");
    assert!(run(follow).starts_with("0\t0\t"));
    run("orders:upsert { { id = 1, qty = 5 }, { id = 101, qty = 7 } } orders:delete(2)");
    assert!(run(follow).starts_with("3\t10\t"));
    // Another reader has its own position, and a position can be moved.
    assert!(run(&follow.replace("billing", "audit")).starts_with("103\t5060\t"));
    assert!(run(&format!("shop:reader('billing'):seek(0) {follow}")).starts_with("103\t5060\t"));
    // A transaction whose handler fails is not handled, and those before it are.
    let failed = run(r#"
        shop:reader("picky"):follow(function(tx)
            for change in tx:changes() do
                if change.op == "insert" and change.key.id == 3 then error("no threes") end
            end
        end, { live = false })
    "#
    .replace("shop:reader", "print(pcall(function() shop:reader")
    .replace("{ live = false })", "{ live = false }) end))")
    .as_str());
    assert!(failed.starts_with("false") && failed.contains("no threes"), "{failed}");
    assert!(run(&follow.replace("billing", "picky")).starts_with("101\t5057\t"));
    for (program, expected) in [
        ("shop:reader(':archive')", "is hawk's"),
        ("shop:reader('x'):follow(print, { live = 1 })", "live is true or false"),
        (
            "shop:reader('x'):follow(print, { lively = true })",
            "no option is called",
        ),
        (
            "shop:reader('x'):seek(100000) shop:reader('x'):follow(print)",
            "is not its own",
        ),
    ] {
        let run = hawk(&[&format!("shop = connect('hawk://{address}/shop'); {program}")], "");
        assert!(
            !run.success && run.stderr.contains(expected),
            "{program}: {}",
            run.stderr
        );
    }
    server.stop();
    // The positions are kept as the store is.
    let (_server, address) = kept(&dir, "data", "127.0.0.1:0", "");
    let lsn = hawk(
        &[&format!(
            "print(connect('hawk://{address}/shop'):reader('billing'):lsn())"
        )],
        "",
    );
    assert_ne!(lsn.stdout, "nil\n", "{}", lsn.stderr);
}

#[test]
fn a_follower_takes_commits_as_they_are_made_and_outlives_its_server() {
    let dir = dir("follow_live");
    let (server, address) = kept(&dir, "data", "127.0.0.1:0", "");
    let write = |program: &str| {
        let run = hawk(
            &[&format!(
                "orders = connect('hawk://{address}/shop'):table('orders') {program}"
            )],
            "",
        );
        assert!(run.success, "{}", run.stderr);
    };
    write("orders:insert { id = 1, qty = 1 }");
    let follower = format!(
        r#"
        local copy = store("copy"):table("orders", schema({{ id = types.integer, qty = types.integer }}, {{ key = "id" }}))
        local tries = 0
        connect("hawk://{address}/shop", {{ compress = true }}):reader("copy"):follow(function(tx)
            for change in tx:changes {{ table = "orders" }} do
                if change.op == "schema" then return end
                if change.key.id == 3 then
                    tries = tries + 1
                    if tries == 1 then error("not yet") end
                end
                if change.after then copy:upsert(change.after) else copy:delete(change.key) end
                print(change.op, change.key.id, change.after and change.after.qty)
            end
        end)
        print "following"
        "#
    );
    let following = Running::start(&dir, "follow.lua", &follower);
    following.line("insert\t1\t1");
    write("orders:insert { id = 2, qty = 2 }");
    following.line("insert\t2\t2");
    // A failure is told, and the transaction comes again, before the next.
    write("orders:insert { id = 3, qty = 3 } orders:insert { id = 4, qty = 4 }");
    assert!(following.line("hawk: follow: LSN").contains("not yet"));
    following.line("insert\t3\t3");
    following.line("insert\t4\t4");
    server.stop();
    following.line("trying again");
    let (server, _) = kept(&dir, "data", &address, "");
    write("orders:update { id = 4, qty = 40 }");
    following.line("update\t4\t40");
    // A follower that stops goes on from where it was.
    following.stop();
    write("orders:delete(1)");
    let following = Running::start(&dir, "follow.lua", &follower);
    following.line("delete\t1\tnil");
    // Another that follows as the same reader takes its place.
    let other = Running::start(
        &dir,
        "other.lua",
        &format!("connect('hawk://{address}/shop'):reader('copy'):follow(|tx => print('other', tx.lsn)|)"),
    );
    assert!(following.line("no longer followed").contains("same reader"));
    write("orders:insert { id = 5, qty = 5 }");
    other.line("other");
    drop(other);
    following.stop();
    // Its LSNs mean nothing in another store at the same address.
    let third = Running::start(&dir, "third.lua", &follower.replace("\"copy\")", "\"third\")"));
    third.line("insert\t5\t5");
    server.stop();
    third.line("trying again");
    // It has more commits, so the follower's place is within its log.
    let filled = format!(
        "local t = store('{}', {{ keep = '1h' }}):table('orders', schema({{ id = types.integer, qty = types.integer }}, {{ key = 'id' }})) \
         for i = 1, 50 do t:insert {{ id = i, qty = i }} end",
        dir.join("another").display()
    );
    assert!(hawk(&[&filled], "").success);
    let _other = kept(&dir, "another", &address, "");
    assert!(third.line("no longer followed").contains("another store"));
    drop(third);
    let copied = hawk(
        &[&format!("store('{}'):table('orders', schema({{ id = types.integer, qty = types.integer }}, {{ key = 'id' }})):rows():select {{ 'id', 'qty' }}", dir.join("copy").display())],
        "",
    );
    assert_eq!(
        copied.stdout, "{\"id\":2,\"qty\":2}\n{\"id\":3,\"qty\":3}\n{\"id\":4,\"qty\":40}\n",
        "{}",
        copied.stderr
    );
}

#[cfg(target_os = "linux")]
#[test]
fn many_followers_and_timers_share_a_few_threads() {
    let dir = dir("follow_many");
    let (server, address) = kept(&dir, "data", "127.0.0.1:0", "");
    let program = format!(
        r#"
        local seen, ticked, told = {{}}, {{}}, false
        local function tell()
            if not told and #seen == 100 and #ticked == 200 then told = true print("all came") end
        end
        for i = 1, 100 do
            connect("hawk://{address}/shop"):reader("r" .. i):follow(function(tx)
                for change in tx:changes {{ table = "orders" }} do
                    if change.op == "insert" then table.insert(seen, i) tell() end
                end
            end)
        end
        for i = 1, 200 do
            local timer
            timer = every("20ms", function() timer:stop() table.insert(ticked, i) tell() end)
        end
        every("1h", function() end)
        print "following"
        "#
    );
    let following = Running::start(&dir, "many.lua", &program);
    following.line("following");
    let run = hawk(
        &[&format!(
            "connect('hawk://{address}/shop'):table('orders'):insert {{ id = 1, qty = 1 }}"
        )],
        "",
    );
    assert!(run.success, "{}", run.stderr);
    following.line("all came");
    let threads = std::fs::read_dir(format!("/proc/{}/task", following.child.id())).unwrap();
    let threads = threads.count();
    assert!(threads < 50, "{threads} threads");
    following.stop();
    server.stop();
}

#[test]
fn a_follower_stops_after_too_many_failures_and_says_how_it_is() {
    let dir = dir("follow_status");
    let program = r#"
        local shop = store("data", { keep = "1h" })
        local orders = shop:table("orders", schema({ id = types.integer }, { key = "id" }))
        orders:insert { id = 1 }
        orders:insert { id = 2 }
        serve("hawk://127.0.0.1:0"):store("shop", shop)
        every("50ms", function()
            for _, reader in ipairs(shop:readers()) do
                print("reader", reader.name, reader.lsn, reader.lag, reader.following)
            end
        end)
    "#;
    let server = Running::start(&dir, "server.lua", program);
    let line = server.line("serving hawk://");
    let address = line.rsplit("hawk://").next().unwrap();
    let follow = format!(
        r#"
        follower = connect("hawk://{address}/shop"):reader("billing"):follow(function(tx)
            for change in tx:changes() do
                if change.key.id == 2 then error("no twos") end
            end
        end, {{ tries = 3 }})
        "#
    );
    let timed = format!(
        r#"{follow} every("50ms", function()
            local is = follower:status()
            print(is.state, is.lsn, is.lag, is.failures, is.error)
        end)"#
    );
    let following = Running::start(&dir, "timed.lua", &timed);
    let line = following.line("retrying\t2\t1\t1");
    assert!(line.contains("no twos"), "{line}");
    following.line("failed too many times");
    following.line("stopped\t2\t1\t3");
    server.line("reader\tbilling\t2\t1\ttrue");
    drop(following);
    // The position is logged as the follower goes, which is a commit more.
    server.line("reader\tbilling\t2\t2\tfalse");
    let run = hawk(&[&follow], "");
    assert!(!run.success && run.stderr.contains("no twos"), "{}", run.stderr);
}

#[test]
fn a_peer_is_held_to_the_sandbox_and_its_limits() {
    peers("peer_limits", |address| {
        for (program, expected) in [
            ("shop:run('store(\"x\")')", "attempt to call a nil value"),
            ("shop:run('io.open(\"/etc/passwd\")')", "attempt to call a nil value"),
            ("shop:run('while true do end')", "ran past its limit of 1s"),
            ("shop:run('orders:upgrade()')", "a query cannot use upgrade()"),
            ("shop:run('orders:rows():write(\"x.csv\")')", "write"),
            ("shop:run('return function() end')", "run: "),
            (
                "local n = 0; shop:run(function() n = n + 1 end)",
                "assigns the local `n`",
            ),
            (
                "local t = {}; shop:run(function() return t end)",
                "the local `t` holds a table",
            ),
            (
                "local f = print; shop:run(function() f() end)",
                "the local `f` holds a function",
            ),
            ("shop:run(print)", "expected text, or a function written as"),
            ("shop:run(5)", "expected a function or text, got integer"),
        ] {
            let run = peer(address, program);
            assert!(
                !run.success && run.stderr.contains(expected),
                "{program}: {}",
                run.stderr
            );
        }
        // The server goes on after each.
        assert_eq!(peer(address, "print(orders:get(1).qty)").stdout, "5\n");
        for (url, options, expected) in [
            (format!("hawk://{address}/shop"), "", "the token is not the server's"),
            (
                format!("hawk://{address}/shop"),
                ", { token = 'secreT' }",
                "the token is not the server's",
            ),
            (
                format!("hawk://{address}/none"),
                ", { token = 'secret' }",
                "no store called \"none\"",
            ),
            (format!("hawk://{address}"), "", "names no store"),
            ("hawk://127.0.0.1:1/shop".to_string(), "", "cannot connect"),
            ("hawk://192.0.2.1:7070/shop".to_string(), "", "is not on this machine"),
            (
                "ftp://127.0.0.1:1/shop".to_string(),
                "",
                "is not an address such as hawk://",
            ),
            (
                format!("hawk://{address}/shop"),
                ", { timeout = 'x' }",
                "not an interval",
            ),
        ] {
            let error = failure(&[&format!("connect('{url}'{options})")], "");
            assert!(error.contains(expected), "{url}: {error}");
        }
    });
    let error = failure(&["serve('hawk://0.0.0.0:0')"], "");
    assert!(error.contains("0.0.0.0:0 is not on this machine"), "{error}");
}

/// Requests that wait for no reply run in the order they are sent. One that fails leaves
/// the rest to run, and its failure is given once.
#[test]
fn a_peer_sends_requests_without_waiting() {
    peers("peer_pipelined", |address| {
        let run = peer(
            address,
            r#"
            local shop, orders = shop, orders
            local later = shop:pipelined()
            local sent = later:table("orders")
            for id = 100, 299 do sent:insert { id = id, customer = "many", qty = 0 } end
            for _ = 1, 3 do
                for id = 100, 299 do
                    later:transaction(function(id) orders:update { id = id, qty = orders:get(id).qty + 1 } end, id)
                end
            end
            local count = later:run(function()
                return orders:rows():where(|customer == "many"|):select { n = count(), qty = sum("qty") }
            end)
            local one, none = sent:get(1), sent:get(77)
            later:wait()
            print(one:wait().customer, none:wait(), one:wait().customer)
            count:wait():write()
            local bad, good = sent:insert { id = 1, customer = "ann" }, sent:delete(2)
            local _, failed = pcall(function() bad:wait() end)
            print((tostring(failed):gsub("\nstack.*", "")))
            print(good:wait())
            later:wait()
            sent:insert { id = 1, customer = "ann" }
            sent:update { id = 3, qty = 10 }
            for _ = 1, 2 do print((pcall(function() later:wait() end))) end
            print(orders:get(3).qty)
            "#,
        );
        assert!(run.success, "{}", run.stderr);
        assert!(run.stdout.contains("{\"n\":200,\"qty\":600}"), "{}", run.stdout);
        let printed: Vec<&str> = run.stdout.lines().filter(|line| !line.starts_with('{')).collect();
        assert_eq!(printed[0], "ann\tnil\tann", "{}", run.stdout);
        assert!(
            printed[1].contains("insert: orders: a row has this key"),
            "{}",
            run.stdout
        );
        assert_eq!(printed[2..], ["true", "false", "true", "10"], "{}", run.stdout);
    });
}

/// A cancelled request stops if it runs, and does not start if it waits for another.
#[test]
fn a_peer_cancels_a_request() {
    peers("peer_cancel", |address| {
        let run = peer(
            address,
            r#"
            local later = shop:pipelined()
            local running = later:run("while true do end")
            local waiting = later:table("orders"):delete(1)
            waiting:cancel()
            running:cancel()
            for _, pending in ipairs { running, waiting } do
                local _, failed = pcall(function() pending:wait() end)
                print(failed)
            end
            print(orders:get(1).customer)
            local done = later:table("orders"):get(1)
            later:wait()
            done:cancel()
            print(done:wait().customer)
            "#,
        );
        assert!(run.success, "{}", run.stderr);
        assert_eq!(
            run.stdout.matches("the request was cancelled").count(),
            2,
            "{}",
            run.stdout
        );
        let given: Vec<&str> = run.stdout.lines().filter(|line| *line == "ann").collect();
        assert_eq!(given.len(), 2, "{}", run.stdout);
        // Such a message is shown whole where nothing catches it.
        let run = peer(
            address,
            "local sent = shop:pipelined():run('while true do end'); sent:cancel(); sent:wait()",
        );
        assert!(run.stderr.contains("run: the request was cancelled"), "{}", run.stderr);
        // A request that is not answered in time is cancelled, so it holds nothing up.
        let program = format!(
            "local shop = connect('hawk://{address}/shop', {{ token = 'secret', timeout = '200ms' }})
            local _, failed = pcall(function() shop:run('while true do end') end)
            print(failed)
            print(shop:run('1 + 1'))"
        );
        let run = peer(address, &program);
        assert!(run.success, "{}", run.stderr);
        assert!(run.stdout.contains("did not reply within 0.2s"), "{}", run.stdout);
        assert_eq!(run.stdout.lines().last(), Some("2"), "{}", run.stdout);
    });
}

/// Rows past one block come in parts, and other replies go between them. What nobody
/// waits for, or is cancelled, stops taking the connection's window.
#[test]
fn a_peer_takes_many_rows() {
    const SERVER: &str = r#"
        local shop = store("data")
        local many = shop:table("many", schema({
            id = types.integer, name = types.text, price = types.decimal, level = types.enum { "low", "high" },
        }, { key = "id" }))
        local rows = {}
        for id = 1, 150000 do
            rows[id] = { id = id, name = "name " .. id, price = decimal(id .. ".25"), level = id % 2 == 0 and "low" or "high" }
        end
        many:insert(rows)
        local server = serve("hawk://127.0.0.1:0", { token = "secret" })
        server:store("shop", shop)
        server:store("small", shop, { memory = "2MB" })
    "#;
    let mut sent = false;
    let run = serving("peer_many", SERVER, |address| {
        for options in ["", ", compress = true"] {
            let run = hawk(
                &[&format!(
                    r#"
                    local shop = connect("hawk://{address}/shop", {{ token = "secret"{options} }})
                    local many, later = shop:table("many"), shop:pipelined()
                    local all = later:run(function() return many:rows() end)
                    local left = later:run(function() return many:rows() end)
                    local stopped = later:run(function() return many:rows() end)
                    print(many:get(7).name)
                    stopped:cancel()
                    left = nil
                    collectgarbage()
                    local rows = all:wait()
                    rows:select {{ n = count(), ids = sum("id"), price = sum("price"), first = min("level"), name = max("name") }}:write()
                    rows:where |id == 149999|:write()
                    print((pcall(function() stopped:wait() end)))
                    for _ = 1, 3 do shop:run(function() return many:rows():head(70000) end) end
                    print(many:get(8).name)
                    "#
                )],
                "",
            );
            assert!(run.success, "{}", run.stderr);
            for part in [
                "name 7\n",
                "\"n\":150000,\"ids\":11250075000,\"price\":11250112500.00",
                "\"name\":\"name 99999\"",
                "{\"id\":149999,\"name\":\"name 149999\",\"price\":149999.25,\"level\":\"high\"}",
                "name 8\n",
            ] {
                assert!(run.stdout.contains(part), "{options}: {part} is not in {}", run.stdout);
            }
        }
        let error = failure(
            &[&format!(
                "connect('hawk://{address}/small', {{ token = 'secret' }}):run('many:rows()')"
            )],
            "",
        );
        assert!(error.contains("the result is larger than the 2"), "{error}");
        sent = true;
    });
    assert!(sent && run.success, "{}", run.stderr);
}

/// Programs share what their sandbox is made from, and the programs compiled before,
/// and none sees what another changed.
#[test]
fn a_peers_program_changes_nothing_for_the_next() {
    peers("peer_apart", |address| {
        let run = peer(
            address,
            r#"
            shop:run("string.upper = nil; sum = nil; json.encode = 5; left = 1; orders = nil")
            local probe = "return string.upper('a'), type(sum), json.encode { 1 }, left, orders:get(1).qty"
            print(shop:run(probe))
            shop:run("n = (n or 0) + 1; return n")
            print(shop:run("n = (n or 0) + 1; return n"))
            local total = 0
            for round = 1, 2 do
                for n = 1, 200 do total = total + shop:run("... + " .. n, round) end
            end
            print(total)
            "#,
        );
        assert!(run.success, "{}", run.stderr);
        assert_eq!(run.stdout, "A\tfunction\t[1]\tnil\t5\n1\n40800\n");
    });
}

/// Bytes that are not the protocol close a connection, and leave the server to the rest.
#[test]
fn a_server_of_peers_survives_what_is_not_a_peer() {
    use std::io::Read;
    use std::net::{Shutdown, TcpStream};
    peers("peer_garbage", |address| {
        let hello = |length: u32, rest: &[u8]| [&length.to_le_bytes()[..], rest].concat();
        for bytes in [
            b"GET / HTTP/1.1\r\n\r\n".to_vec(),
            hello(0, b""),
            hello(6, &[1, 0, 0, 0, 0, 0]),
            hello(6, &[99, 0, 0, 0, 0, 0]),
            hello(7, &[3, 0, 0, 0, 0, 0, 1]),
            hello(u32::MAX, &[1; 64]),
            hello(40, &[1, 0, 0]),
            hello(6, &[6, 0, 0, 0, 0, 0]),
            hello(10, &[7, 0, 0, 0, 0, 0, 255, 255, 255, 255]),
        ] {
            let mut stream = TcpStream::connect(address).unwrap();
            stream.write_all(&bytes).unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
            let mut answer = Vec::new();
            let _ = stream.read_to_end(&mut answer);
            assert!(answer.len() < 200, "{answer:?}");
        }
        assert_eq!(peer(address, "print(orders:get(1).qty)").stdout, "5\n");
    });
}

#[test]
fn a_route_defined_again_replaces_and_servers_and_timers_stop() {
    let program = r#"
        local api = serve("http://127.0.0.1:0")
        api:get("/hi", function() return { n = 1 } end)
        api:get("/hi", function() return { n = 2 } end)
        local gone = serve("http://127.0.0.1:0")
        gone:get("/x", function() return {} end)
        gone:stop()
        local timer = every("1s", function() end)
        timer:stop()
    "#;
    let run = serving("replaced", program, |address| {
        let (status, _, body) = request(address, "GET /hi HTTP/1.1", "");
        assert_eq!((status, body.as_str()), (200, "{\"n\":2}\n"));
    });
    assert!(run.stderr.matches("serving http").count() == 2, "{}", run.stderr);
}

#[test]
fn a_table_is_drawn_for_a_person_to_read() {
    let wide = "id,customer,amount,note\n1,ann,12.5,\"one\ntwo\"\n2,日本語,,\u{1b}[31mred\n30,bob,7,\n";
    let run = hawk(
        &["-i", "csv", "-o", "table", "--table-style", "ascii", "where 'id'"],
        wide,
    );
    assert_eq!(
        run.stdout,
        "+----+----------+--------+---------------+\n\
         | id | customer | amount | note          |\n\
         +----+----------+--------+---------------+\n\
         |  1 | ann      |   12.5 | one\\ntwo      |\n\
         |  2 | 日本語   |        | \\u{1b}[31mred |\n\
         | 30 | bob      |      7 |               |\n\
         +----+----------+--------+---------------+\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-o", "table", "where 'a'"],
        "{\"a\":1,\"b\":[1,2]}\n{\"c\":\"x\",\"a\":22}\n",
    );
    assert_eq!(
        run.stdout,
        "╭────┬───────┬───╮\n│  a │ b     │ c │\n┝━━━━┿━━━━━━━┿━━━┥\n│  1 │ [1,2] │   │\n│ 22 │       │ x │\n╰────┴───────┴───╯\n",
        "{}",
        run.stderr
    );
}

#[test]
fn a_table_copes_with_no_rows_and_no_names() {
    let run = hawk(
        &["-i", "csv", "-o", "table", "--table-style", "ascii", "where 'id > 9'"],
        "id,name\n1,a\n",
    );
    assert_eq!(
        run.stdout, "+----+------+\n| id | name |\n+----+------+\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-o", "table", "--table-style", "ascii", "where 'true'"],
        "a b c\nd e\n",
    );
    assert_eq!(
        run.stdout, "+---+---+---+\n| a | b | c |\n| d | e |   |\n+---+---+---+\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-i", "json", "-o", "table", "where 'a'"], "");
    assert_eq!(run.stdout, "", "{}", run.stderr);
    let error = failure(&["-i", "table", "{ 1 }"], "a\n");
    assert!(error.contains("invalid value 'table' for '--input-format"), "{error}");
    let error = failure(&["source('x.csv', { format = 'table' }):write()"], "");
    assert!(error.contains("a drawn table cannot be read"), "{error}");
}

/// Runs the interactive mode over `ORDERS` in a file, with `entries` typed into it.
fn repl(test: &str, entries: &str) -> Run {
    let dir = dir(test);
    let orders = file(&dir, "orders.csv", ORDERS);
    let mut child = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(["--repl", &orders])
        .env("HOME", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(entries.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
        success: output.status.success(),
        code: output.status.code(),
    }
}

#[test]
fn the_repl_shows_what_each_entry_gives() {
    let run = repl(
        "repl_entries",
        "ann = where 'customer == \"ann\"'\nann {\n 'id' }\n1 + 2\n",
    );
    assert_eq!(
        run.stdout, "╭────╮\n│ id │\n┝━━━━┥\n│  1 │\n│  4 │\n╰────╯\n(2 rows)\n3\n",
        "{}",
        run.stderr
    );
    assert!(run.success);
}

#[test]
fn the_repl_carries_on_after_an_error_and_takes_commands() {
    let run = repl(
        "repl_commands",
        "nope()\n.format csv\nhead(1) { 'id' }\n.wat\n.quit\nhead(1)\n",
    );
    assert_eq!(run.stdout, "id\n1\n", "{}", run.stderr);
    assert!(
        run.stderr.contains("attempt to call a nil value (global 'nope')"),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("stack traceback"), "{}", run.stderr);
    assert!(run.stderr.contains("unknown command; see .help"), "{}", run.stderr);
    let run = hawk(&["--repl"], "input\n");
    assert!(
        run.stderr
            .contains("there is no input; give hawk files to read, or use source()"),
        "{}",
        run.stderr
    );
}

#[test]
fn the_repl_shows_a_table_that_is_not_columns_as_json() {
    let run = repl(
        "repl_values",
        ".sample\nstock:get('pen')\njson.decode('{\"a\": [1, 2]}')\nhead(1) { 'id' }\n?update\n",
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert!(
        run.stdout
            .contains("{\"item\":\"pen\",\"name\":\"Ballpoint pen\",\"qty\":120}\n{\"a\":[1,2]}\n"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("│ id │\n┝━━━━┥\n│  1 │"), "{}", run.stdout);
    assert!(
        run.stdout
            .contains("For example:\n\n    stock:update { item = \"ink\", qty = 12 }\n"),
        "{}",
        run.stdout
    );
}

/// Runs each query over a fresh read of `name` and over a snapshot of it replayed in
/// the REPL, and checks that the two give the same output.
fn replays_as_read(test: &str, name: &str, content: &str, queries: &[&str]) {
    let dir = dir(test);
    let path = file(&dir, name, content);
    let source = match name.ends_with(".csv") {
        true => format!("source('{path}', {{ ragged = 'ignore' }})"),
        false => format!("source('{path}')"),
    };
    // With a budget of 1K every block is spilled to a file in `spill`.
    let spill = dir.join("spill");
    fs::create_dir_all(&spill).unwrap();
    let spilling = ["--repl", "--memory", "1K", "--temp-dir", spill.to_str().unwrap()];
    for args in [&["--repl"][..], &spilling[..]] {
        for format in ["csv", "json"] {
            for query in queries {
                let entries = format!(
                    ".format {format}\nheld = {source}:snapshot()\nheld:head(0)\nprint('--')\n\
                     {source}:{query}\nprint('--')\nheld:{query}\n"
                );
                let run = hawk(args, &entries);
                let parts: Vec<&str> = run.stdout.split("--\n").collect();
                assert_eq!(parts.len(), 3, "{query}: {}{}", run.stdout, run.stderr);
                assert!(!parts[1].is_empty(), "{query} gave nothing: {}", run.stderr);
                assert_eq!(parts[1], parts[2], "{args:?} {format} {query}: {}", run.stderr);
            }
        }
    }
    assert_eq!(
        fs::read_dir(&spill).unwrap().count(),
        0,
        "spilled files were left behind"
    );
}

#[test]
fn a_replayed_snapshot_gives_what_a_read_gives() {
    // The second block has `007` among whole numbers, decimals of another scale, and
    // text that reads as a number among words.
    let mut csv = String::from("id,a,d,k,t,b\n");
    for row in 0..70_000 {
        let a = if row > 66_000 && row % 7 == 0 {
            "007".to_string()
        } else {
            (row % 100).to_string()
        };
        let d = if row > 66_000 && row % 5 == 0 { "1.5" } else { "2.25" };
        let k = ["x", "y", "12", "", "z"][row % 5];
        let b = ["true", "false", ""][row % 3];
        csv.push_str(&format!("{row},{a},{d},{k},\"t, {row}\",{b}\n"));
    }
    replays_as_read(
        "replay_csv",
        "held.csv",
        &csv,
        &[
            "tail(3)",
            "where(|a == 7|):select { n = count() }",
            "where 'id > 69998'",
            "select { s = count('a'), d = sum('d'), m = max('id') }",
            "select { 'k', n = count(), s = sum('d') }",
            "where(|r => r.k == '12'|):select { n = count() }",
            "where(|d > 2|):select { n = count() }",
            "sort({ 'k', 'id' }):head(5)",
            "distinct { 'k' }",
            "where 'a > 90':select { 'id', 'k', 't' }",
            "sort { 'd', 'id' }",
            "where 'id > 65000':sort({ 'a', 'id' }):select { 'id', 'a' }",
        ],
    );
    let mut json = String::new();
    for row in 0..400 {
        match row % 3 {
            0 => json.push_str(&format!("{{\"id\": {row}, \"x\": \"{row}\", \"n\": null}}\n")),
            1 => json.push_str(&format!("{{\"x\": {row}.5, \"id\": {row}, \"tags\": [1, \"a\"]}}\n")),
            _ => json.push_str(&format!("{{\"id\": {row}, \"o\": {{\"p\": {row}}}}}\n")),
        }
    }
    replays_as_read(
        "replay_json",
        "held.json",
        &json,
        &[
            "tail(4)",
            "select({ 'x', 'o.p' }):tail(4)",
            "select { n = count(), s = sum('id') }",
        ],
    );
    let mut text = String::new();
    for row in 0..300 {
        text.push_str(&format!("{row}  user{}   {}\n", row % 4, "x ".repeat(row % 3)));
    }
    replays_as_read(
        "replay_text",
        "held.txt",
        &text,
        &["tail(3)", "select({ 0 }):tail(2)", "select { 2, n = count() }"],
    );
    replays_as_read(
        "replay_ragged",
        "ragged.csv",
        "a,b\n1,2\n3\n4,5,6\n7,8\n",
        &["tail(4)", "select { 'b' }"],
    );
}

#[test]
fn a_snapshot_reads_its_source_once() {
    let dir = dir("repl_snapshot");
    let orders = file(&dir, "orders.csv", "id,qty\n1,5\n2,7\n");
    let other = dir.join("other.csv");
    fs::write(&other, "id\n9\n").unwrap();
    let entries = format!(
        "held = where 'qty > 5':snapshot()\nlive = where 'qty > 5'\n.format csv\nheld\n\
         os.remove('{orders}')\nos.rename('{}', '{orders}')\nheld {{ n = count() }}\nlive {{ n = count() }}\n",
        other.display()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(["--repl", &orders])
        .env("HOME", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(entries.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "id,qty\n2,7\ntrue\ntrue\nn\n1\nn\n0\n",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_snapshot_in_a_program_passes_rows_on() {
    assert_eq!(orders("snapshot():head(1) { 'id' }"), "id\n1\n");
}

/// Two orders as a YAML sequence, with an anchor, a block string and values whose types
/// YAML 1.1 and 1.2 disagree on.
const YAML: &str = "# orders
- id: 1
  customer: ann
  tags: [a, b]
  ship: &addr {city: Paris, zip: \"075\"}
  note: |
    two
    lines
- id: 2
  customer: bob
  ship: *addr
  paid: yes
  done: true
  when: 2024-03-01
  nothing: ~
";

#[test]
fn yaml_is_read_as_rows() {
    let run = hawk(&["-i", "yaml", "-o", "json", "where 'id'"], YAML);
    assert_eq!(
        run.stdout,
        "{\"id\":1,\"customer\":\"ann\",\"tags\":[\"a\",\"b\"],\"ship\":{\"city\":\"Paris\",\"zip\":\"075\"},\"note\":\"two\\nlines\\n\"}\n\
         {\"id\":2,\"customer\":\"bob\",\"ship\":{\"city\":\"Paris\",\"zip\":\"075\"},\"paid\":\"yes\",\"done\":true,\"when\":\"2024-03-01\",\"nothing\":null}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-i", "yaml", "-o", "csv", "{ 'id', city = function(r) return r.ship.city end, day = function(r) return r.when and date(r.when).day end }"],
        YAML,
    );
    assert_eq!(run.stdout, "id,city,day\n1,Paris,\n2,Paris,1\n", "{}", run.stderr);
}

#[test]
fn yaml_documents_and_a_rows_path_give_rows() {
    let documents = "kind: a\nspec: {replicas: 2}\n---\nkind: b\nspec:\n  <<: &d {replicas: 5}\n---\nkind: c\nitems:\n  - n: 1\n  - n: 2\n";
    let run = hawk(
        &[
            "-i",
            "yaml",
            "-o",
            "csv",
            "{ 'kind', n = function(r) return r.spec.replicas end }",
        ],
        documents,
    );
    assert_eq!(run.stdout, "kind,n\na,2\nb,5\nc,\n", "{}", run.stderr);
    let dir = dir("yaml_rows");
    let path = file(&dir, "docs.yml", documents);
    let program = format!("source('{path}', {{ rows = 'items' }}):write()");
    let run = hawk(&["-o", "csv", &program], "");
    assert_eq!(run.stdout, "n\n1\n2\n", "{}", run.stderr);
    let run = hawk(&["-i", "yaml", "-o", "json", "{ total = sum(1) }"], "- 1\n- 2\n");
    assert_eq!(run.stdout, "{\"total\":3}\n", "{}", run.stderr);
    let error = failure(&["-i", "yaml", "where 'a'"], "a: [1\nb: 2\n");
    assert!(
        error.contains("cannot read standard input") && error.contains("line 2"),
        "{error}"
    );
}

#[test]
fn rows_are_written_as_a_yaml_sequence() {
    let run = hawk(
        &["-i", "csv", "-o", "yaml", "where 'id'"],
        "id,name,note\n7,ann,\"a: b\"\n8,,yes\n",
    );
    assert_eq!(
        run.stdout, "- id: 7\n  name: ann\n  note: \"a: b\"\n- id: 8\n  name: null\n  note: \"yes\"\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-i", "yaml", "where 'id == 1'"], YAML);
    let again = hawk(&["-i", "yaml", "-o", "json", "{ 'note', 'tags' }"], &run.stdout);
    assert_eq!(
        again.stdout, "{\"note\":\"two\\nlines\\n\",\"tags\":[\"a\",\"b\"]}\n",
        "{}\n{}",
        run.stdout, again.stderr
    );
    let run = hawk(&["-i", "csv", "-o", "yaml", "where 'id > 9'"], "id\n1\n");
    assert_eq!(run.stdout, "[]\n", "{}", run.stderr);
}

#[test]
fn arrays_and_nulls_survive_a_trip_through_lua() {
    let row = "{\"b\":[1,null,3],\"e\":[],\"m\":{\"z\":1,\"d\":null,\"a\":[null]},\"n\":null}\n";
    let run = hawk(&["-o", "json", "update(function(r) r.x = #r.b end)"], row);
    assert_eq!(
        run.stdout, "{\"b\":[1,null,3],\"e\":[],\"m\":{\"z\":1,\"d\":null,\"a\":[null]},\"n\":null,\"x\":3}\n",
        "{}",
        run.stderr
    );
    let program = "select { b = function(r) return r.b end, e = function(r) return r.e end, \
                   d = function(r) return r.m.d == null end, n = function(r) return r.n == nil end }";
    let run = hawk(&["-o", "json", program], row);
    assert_eq!(
        run.stdout, "{\"b\":[1,null,3],\"e\":[],\"d\":true,\"n\":true}\n",
        "{}",
        run.stderr
    );
    let program = "update(function(r) r.b[2] = nil; r.e[3] = 'x'; r.m.d = nil; r.new = array() end)";
    let run = hawk(&["-o", "json", program], row);
    assert_eq!(
        run.stdout, "{\"b\":[1,null,3],\"e\":[null,null,\"x\"],\"m\":{\"z\":1,\"a\":[null]},\"n\":null,\"new\":[]}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-o", "json", "update(function(r) r.e.key = 1; table.remove(r.b) end)"],
        row,
    );
    assert_eq!(
        run.stdout, "{\"b\":[1,null],\"e\":{\"key\":1},\"m\":{\"z\":1,\"d\":null,\"a\":[null]},\"n\":null}\n",
        "{}",
        run.stderr
    );
}

#[test]
fn an_output_that_is_an_input_is_replaced_at_the_end() {
    let dir = dir("in_place");
    let path = file(&dir, "f.json", "{\"a\":1}\n{\"a\":2}\n");
    let run = hawk(&[&format!("source('{path}'):where('a > 1'):write('{path}')")], "");
    assert_eq!(run.stderr, "");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":2}\n");
    let error = failure(&[&format!("source('{path}'):where('a.b.c > 1'):write('{path}')")], "");
    assert!(error.contains("index"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":2}\n");
    let other = file(&dir, "g.json", "{\"a\":2,\"b\":7}\n");
    let run = hawk(
        &[&format!(
            "source('{other}'):join(source('{path}'), 'a'):write('{path}')"
        )],
        "",
    );
    assert_eq!(run.stderr, "");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":2,\"b\":7}\n");
    let left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left.len(), 2, "{left:?}");
}

#[test]
fn tables_keep_the_order_written() {
    let run = hawk(
        &["-i", "csv", "{ 'id', total = |qty * 2|, 'customer', z = 'qty', 3 }"],
        "id,customer,qty\n1,ann,2\n",
    );
    assert_eq!(run.stdout, "id,total,customer,z,qty\n1,4,ann,2,2\n", "{}", run.stderr);
    let program = "select { v = |{ zeta = 1, alpha = { q = 1, b = 2 }, mid = a }| }";
    let run = hawk(&["-o", "json", program], "{\"a\":1}\n");
    assert_eq!(
        run.stdout, "{\"v\":{\"zeta\":1,\"alpha\":{\"q\":1,\"b\":2},\"mid\":1}}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &[
            "-o",
            "json",
            "update(function(r) r.zz = 1; r.aa = 2; r.m = nil; r.m = 3 end)",
        ],
        "{\"m\":1,\"k\":2}\n",
    );
    assert_eq!(run.stdout, "{\"m\":3,\"k\":2,\"zz\":1,\"aa\":2}\n", "{}", run.stderr);
}

#[test]
fn a_lambda_is_a_function_of_one_expression() {
    let run = hawk(
        &["-i", "csv", "-o", "csv", "local min = 1; return where |qty > min| { 'id', pair = |r => (|a, b => a .. '-' .. b|)(r.id, r.qty)|, k = |=> 7| }"],
        "id,qty\n1,1\n2,5\n",
    );
    assert_eq!(run.stdout, "id,pair,k\n2,2-5,7\n", "{}", run.stderr);
    let error = failure(&["-i", "csv", "where(|r r.qty)"], "id,qty\n1,1\n");
    assert!(error.contains("'|' expected"), "{error}");
}

#[test]
fn a_typed_value_equals_a_number_or_text_of_its_kind() {
    let program = "select { a = |decimal(a) == 1.5|, b = |decimal('2') == 2|, c = |2 == decimal('2')|, \
                   d = |r => decimal(r.a) ~= 1.5|, e = |int128('7') == 7.0|, f = |decimal('1') == money('1', 'USD')| }";
    let run = hawk(&["-o", "json", program], "{\"a\":\"1.50\"}\n");
    assert_eq!(
        run.stdout, "{\"a\":true,\"b\":true,\"c\":true,\"d\":false,\"e\":true,\"f\":false}\n",
        "{}",
        run.stderr
    );
    let error = failure(
        &["-o", "json", "where |date(day) == '2024-03-01'|"],
        "{\"day\":\"2024-03-01\"}\n",
    );
    assert!(
        error.contains("cannot compare \"2024-03-01\" (date) and \"2024-03-01\" (string) with =="),
        "{error}"
    );
    let run = hawk(
        &["-o", "json", "where |date(day) == date('2024-03-01')|"],
        "{\"day\":\"2024-03-01\"}\n",
    );
    assert_eq!(run.stdout, "{\"day\":\"2024-03-01\"}\n", "{}", run.stderr);
}

#[test]
fn sort_puts_numbers_before_text() {
    let input = "code,n\n007,1\n10,2\nx,3\n9,4\n,5\n1.5,6\n";
    let run = hawk(&["-i", "csv", "sort { 'code' } { 'code' }"], input);
    assert_eq!(run.stdout, "code\n1.5\n9\n10\n007\nx\n\"\"\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "sort { desc 'code' } { 'code' }"], input);
    assert_eq!(run.stdout, "code\nx\n007\n10\n9\n1.5\n\"\"\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "{ low = min('code'), high = max('code') }"], input);
    assert_eq!(run.stdout, "low,high\n1.5,x\n", "{}", run.stderr);
}

#[test]
fn unnest_follows_a_path() {
    let input = "{\"id\":1,\"a\":{\"x\":[1,2]}}\n{\"id\":2,\"a\":{}}\n";
    let run = hawk(&["-o", "json", "unnest 'a.x'"], input);
    assert_eq!(
        run.stdout, "{\"id\":1,\"a\":{\"x\":1}}\n{\"id\":1,\"a\":{\"x\":2}}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-o", "json", "unnest('a.x', { keep_empty = true }):where 'id == 2'"],
        input,
    );
    assert_eq!(run.stdout, "{\"id\":2,\"a\":{\"x\":null}}\n", "{}", run.stderr);
}

#[test]
fn a_rows_path_that_no_document_has_is_an_error() {
    let dir = dir("rows_missing");
    let path = file(&dir, "g.json", "{\"a\":1}\n{\"b\":2}\n");
    let error = failure(&[&format!("source('{path}', {{ rows = 'data' }}):write()")], "");
    assert!(
        error.contains("no document has anything at the \"rows\" path \"data\""),
        "{error}"
    );
    let path = file(&dir, "h.json", "{\"a\":1}\n{\"data\":[{\"n\":1}]}\n");
    let run = hawk(&[&format!("source('{path}', {{ rows = 'data' }}):write()")], "");
    assert_eq!(run.stdout, "{\"n\":1}\n", "{}", run.stderr);
}

#[test]
fn a_row_can_be_iterated_and_read_whole_in_update() {
    let program = "select { n = function(r) local k = {} for name in pairs(r) do k[#k + 1] = name end return k end }";
    let run = hawk(&["-o", "json", program], "{\"a\":1,\"b\":null,\"c\":3}\n");
    assert_eq!(run.stdout, "{\"n\":[\"a\",\"c\"]}\n", "{}", run.stderr);
    let run = hawk(&["update(function(r) r[3] = #r[0] end)"], "a  b\n");
    assert_eq!(run.stdout, "a b 4\n", "{}", run.stderr);
    let run = hawk(&["-o", "json", "update(function(r) r.w = r[0].a end)"], "{\"a\":1}\n");
    assert_eq!(run.stdout, "{\"a\":1,\"w\":1}\n", "{}", run.stderr);
}

#[test]
fn print_is_written_in_order_with_the_rows() {
    let program = "begin |print('BEGIN')|:update(function(r) if r[1] == 'b' then print('saw', 'b') io.write('x', 'y\\n') end end)\
                   :finish |=> print('END')|";
    let run = hawk(&[program], "a 1\nb 2\nc 3\n");
    assert_eq!(run.stdout, "BEGIN\na 1\nsaw\tb\nxy\nb 2\nc 3\nEND\n", "{}", run.stderr);
}

#[test]
fn exit_finishes_the_streams_and_sets_the_status() {
    let program = "update(function(r) if r[1] == 'b' then exit(4) end end):finish |print('END')|";
    let run = hawk(&[program], "a 1\nb 2\nc 3\n");
    assert_eq!(
        (run.stdout.as_str(), run.code),
        ("a 1\nEND\n", Some(4)),
        "{}",
        run.stderr
    );
    let run = hawk(&["{ n = count |r => r[1] == 'b' and os.exit(false)| }"], "a 1\nb 2\n");
    assert_eq!(
        (run.stdout.as_str(), run.code, run.stderr.as_str()),
        ("1\n", Some(1), "")
    );
    let run = hawk(
        &["finish |print('F')| :sort { 2 }:update(function(r) exit(2) end)"],
        "a 1\n",
    );
    assert_eq!((run.stdout.as_str(), run.code), ("F\n", Some(2)), "{}", run.stderr);
    let run = hawk(&["exit(3)"], "a\n");
    assert_eq!((run.stdout.as_str(), run.code), ("", Some(3)), "{}", run.stderr);
}

#[test]
fn bytes_that_are_not_utf8_are_replaced() {
    let run = hawk_bytes(
        &["-i", "csv", "-o", "json", "where 'id'"],
        b"id,n\n1,caf\xc3\xa9\n2,\xe9x\n",
    );
    assert_eq!(
        run.stdout,
        "{\"id\":1,\"n\":\"caf\u{e9}\"}\n{\"id\":2,\"n\":\"\u{fffd}x\"}\n"
    );
    assert!(run.stderr.contains("standard input is not all UTF-8"), "{}", run.stderr);
}

#[test]
fn a_lambda_without_parameters_reads_columns_by_name() {
    let input = "id,qty,price\n1,20,2\n2,3,5\n";
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "local min = 5; return where |qty > min| { 'id', total = |qty * price|, up = |tostring(id):rep(2)| }",
        ],
        input,
    );
    assert_eq!(run.stdout, "id,total,up\n1,40,11\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "-o", "csv", "where |nosuch > 1|"], input);
    assert_eq!(run.stdout, "id,qty,price\n", "{}", run.stderr);
}

#[test]
fn a_call_takes_a_lambda_without_brackets_however_it_is_spaced() {
    let input = "id,qty\n1,20\n2,3\n";
    for program in [
        "where |qty > 5| { 'id' }",
        "where|qty > 5|{ 'id' }",
        "where | qty > 5 | { 'id' }",
        "input:where |qty > 5| :select { 'id' }",
        "local function big(f) return where(f) end; return big |qty > 5| { 'id' }",
        "local big = function(f) return where(f) end; return big |qty > 5| { 'id' }",
        "function big(f) return where(f) end; return big |qty > 5| { 'id' }",
        "match |qty > 5| { 'id' } |qty > 100| { 'id' }",
    ] {
        let run = hawk(&["-i", "csv", "-o", "csv", program], input);
        assert_eq!(run.stdout, "id\n1\n", "{program}: {}", run.stderr);
    }
}

#[test]
fn a_program_that_starts_with_a_lambda_or_a_table_is_a_match_or_a_select() {
    let input = "id,qty\n1,20\n2,3\n";
    for program in ["|qty > 5|", "return function(r) return r.qty > 5 end"] {
        let run = hawk(&["-i", "csv", "-o", "csv", program], input);
        assert_eq!(run.stdout, "id,qty\n1,20\n", "{program}: {}", run.stderr);
    }
    let run = hawk(
        &["-i", "csv", "-o", "csv", "|qty > 5| { 'id' } |qty < 5| { 'qty' }"],
        input,
    );
    assert_eq!(run.stdout, "id,qty\n1,\n,3\n", "{}", run.stderr);
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "{ 'id', double = |qty * 2| }:sort { desc 'double' }",
        ],
        "id,qty\n1,3\n2,20\n",
    );
    assert_eq!(run.stdout, "id,double\n2,40\n1,6\n", "{}", run.stderr);
}

#[test]
fn a_bar_after_a_value_is_a_bitwise_or() {
    let program = "local a, b = 4, 1; local t = { n = 2 }; local function f() return 8 end \
                   local x, y, z, w = a | b, a|b, t.n | 1, f() | 1 \
                   return { x = |=> x|, y = |=> y|, z = |=> z|, w = |=> w|, v = |(flags | 1) + 0| }";
    let run = hawk(&["-i", "csv", "-o", "csv", program], "flags\n6\n");
    assert_eq!(run.stdout, "x,y,z,w,v\n5,5,3,9,7\n", "{}", run.stderr);
    let run = hawk(&["max = 5; min = { n = 1 }; print(max | 2, (max | 1), min.n | 2)"], "");
    assert_eq!(run.stdout, "7\t5\t3\n", "{}", run.stderr);
}

#[test]
fn begin_and_finish_take_a_lambda_without_parameters() {
    let run = hawk(&["begin |print('B')| :finish |print('F')|"], "a\n");
    assert_eq!(run.stdout, "B\na\nF\n", "{}", run.stderr);
}

#[test]
fn update_with_a_table_keeps_every_column() {
    let csv = "id,qty,price\n1,20,2\n2,3,5\n";
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "update { total = |qty * price|, qty = |qty + 1|, was = 'qty' }",
        ],
        csv,
    );
    assert_eq!(
        run.stdout, "id,qty,price,total,was\n1,21,2,40,20\n2,4,5,15,3\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "update { rank = row_number():window { order = { desc 'qty' } } }",
        ],
        csv,
    );
    assert_eq!(run.stdout, "id,qty,price,rank\n1,20,2,1\n2,3,5,2\n", "{}", run.stderr);
    let run = hawk(
        &["-o", "json", "update { total = |qty * 2|, id = |id * 10| }"],
        "{\"id\":1,\"qty\":2,\"tag\":\"a\"}\n{\"qty\":5,\"id\":2}\n",
    );
    assert_eq!(
        run.stdout, "{\"id\":10,\"qty\":2,\"tag\":\"a\",\"total\":4}\n{\"qty\":5,\"id\":20,\"total\":10}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["update { next = |r => r[2] + 1| }"], "a 3\nb 4\n");
    assert_eq!(run.stdout, "a 3 4\nb 4 5\n", "{}", run.stderr);
    let error = failure(&["-i", "csv", "update { 'id' }"], csv);
    assert!(error.contains("every column needs a name"), "{error}");
    let error = failure(&["-i", "csv", "update { n = count() }"], csv);
    assert!(error.contains("needs over() or window()"), "{error}");
}

/// The columns a `where` is given hold an aggregate of a whole group, and the rows that
/// pass come out as they went in.
#[test]
fn a_condition_reads_aggregates_of_the_rows_group() {
    let csv = "name,dept,team,pay\nann,eng,a,30\nbob,eng,b,20\ncat,ops,a,10\ndan,ops,a,50\n";
    let ann = "ann,eng,a,30\n";
    let dan = "dan,ops,a,50\n";
    for (program, rows) in [
        (
            r#"where(|pay > mean|, { mean = avg("pay"):over("dept") })"#,
            format!("{ann}{dan}"),
        ),
        (
            r#"input:where("pay > mean", { mean = avg("pay"):over("dept") })"#,
            format!("{ann}{dan}"),
        ),
        (r#"where(|pay == most|, { most = max("pay"):over() })"#, dan.to_string()),
        (
            r#"where(|n > 1|, { n = count():over("dept", "team") })"#,
            format!("cat,ops,a,10\n{dan}"),
        ),
        (
            r#"where(|pay > low * 2|, { low = min("pay"):where(|team == "a"|):over("dept") })"#,
            dan.to_string(),
        ),
        (r#"where(|double > 90|, { double = |pay * 2| })"#, dan.to_string()),
    ] {
        let run = hawk(&["-i", "csv", "-o", "csv", program], csv);
        assert_eq!(
            run.stdout,
            format!("name,dept,team,pay\n{rows}"),
            "{program}: {}",
            run.stderr
        );
    }
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            r#"update { mean = avg("pay"):over("dept") }:select { "name", "mean" }"#,
        ],
        csv,
    );
    assert_eq!(
        run.stdout, "name,mean\nann,25\nbob,25\ncat,30\ndan,30\n",
        "{}",
        run.stderr
    );
    let json = "{\"id\":1,\"pay\":2,\"tag\":\"a\"}\n{\"pay\":6,\"id\":2}\n";
    let run = hawk(
        &["-o", "json", r#"where(|pay > mean|, { mean = avg("pay"):over() })"#],
        json,
    );
    assert_eq!(run.stdout, "{\"pay\":6,\"id\":2}\n", "{}", run.stderr);
    for (input, program, expected) in [
        (
            csv,
            r#"where(|pay > 1|, { pay = avg("pay"):over() })"#,
            "already have a column \"pay\"",
        ),
        (
            csv,
            r#"where(|n > 1|, { n = count() })"#,
            "where: count for \"n\" needs over() or window()",
        ),
        (
            csv,
            r#"where(|n > 1|, { n = count():over(dept) })"#,
            "over: expected a column, got nil",
        ),
        (
            csv,
            r#"update { n = rank():over("dept") }"#,
            "rank: takes no over; use window()",
        ),
    ] {
        let error = failure(&["-i", "csv", program], input);
        assert!(error.contains(expected), "{program}: {error}");
    }
    let error = failure(&["-o", "json", r#"where(|pay > 1|, { pay = count():over() })"#], json);
    assert!(error.contains("already have a column \"pay\""), "{error}");
    let error = failure(&[r#"where(|n > 1|, { n = count():over() })"#], "a 3\nb 4\n");
    assert!(error.contains("the rows have no column names"), "{error}");
}

/// `matching` stands for the columns whose names a pattern matches, in input order,
/// passing over the columns a table names and those an earlier pattern chose.
#[test]
fn matching_chooses_columns_by_name() {
    let csv = "region,id,q1,q2,qty\nnorth,1,10,20,5\nsouth,2,1,2,6\nnorth,3,100,200,7\n";
    let cases = [
        (
            "select { 'id', matching '^q[0-9]$' }",
            "id,q1,q2\n1,10,20\n2,1,2\n3,100,200\n",
        ),
        (
            "select { 'qty', matching }",
            "qty,region,id,q1,q2\n5,north,1,10,20\n6,south,2,1,2\n7,north,3,100,200\n",
        ),
        (
            "select { 'id', matching():as 'x_{}' }",
            "id,x_region,x_q1,x_q2,x_qty\n1,north,10,20,5\n2,south,1,2,6\n3,north,100,200,7\n",
        ),
        (
            "select { 'qty', matching '' }",
            "qty,region,id,q1,q2\n5,north,1,10,20\n6,south,2,1,2\n7,north,3,100,200\n",
        ),
        (
            "select { matching '', 'region' }",
            "id,q1,q2,qty,region\n1,10,20,5,north\n2,1,2,6,south\n3,100,200,7,north\n",
        ),
        (
            "select { matching '^q[0-9]', matching '^q' }",
            "q1,q2,qty\n10,20,5\n1,2,6\n100,200,7\n",
        ),
        (
            "select { 'id', matching '^q([0-9])$':as('quarter_{1}') }",
            "id,quarter_1,quarter_2\n1,10,20\n2,1,2\n3,100,200\n",
        ),
        ("select { 'id', matching '^nosuch' }", "id\n1\n2\n3\n"),
        ("select { matching [[^q\\d$]] }", "q1,q2\n10,20\n1,2\n100,200\n"),
        ("select { matching '(?i)^Q1' }", "q1\n10\n1\n100\n"),
        (
            "select { matching |name => #name > 3| }",
            "region\nnorth\nsouth\nnorth\n",
        ),
        ("drop { matching '^q' }", "region,id\nnorth,1\nsouth,2\nnorth,3\n"),
        ("drop { matching '^nosuch' }", csv),
        (
            "select { 'region', sum(matching '^q[0-9]') }",
            "region,q1,q2\nnorth,110,220\nsouth,1,2\n",
        ),
        (
            "select { 'region', sum(matching '^q[0-9]'):as('{}_sum'), max(matching '^q[0-9]'):as('{}_max') }",
            "region,q1_sum,q2_sum,q1_max,q2_max\nnorth,110,220,100,200\nsouth,1,2,1,2\n",
        ),
        (
            "select { 'region', sum(matching '') }",
            "region,id,q1,q2,qty\nnorth,4,110,220,12\nsouth,2,1,2,6\n",
        ),
        (
            "select { matching '^region$', n = count() }",
            "region,n\nnorth,2\nsouth,1\n",
        ),
        ("sort { desc(matching '^q1') } { 'id' }", "id\n3\n1\n2\n"),
        (
            "where |id == 1|:unpivot { matching '^q[0-9]', name = 'quarter', value = 'amount' }",
            "region,id,qty,quarter,amount\nnorth,1,5,q1,10\nnorth,1,5,q2,20\n",
        ),
        (
            "select { 'id', matching '^q[0-9]', running = sum('qty'):window() }",
            "id,q1,q2,running\n1,10,20,5\n2,1,2,11\n3,100,200,18\n",
        ),
    ];
    for (program, expected) in cases {
        let run = hawk(&["-i", "csv", "-o", "csv", program], csv);
        assert_eq!(run.stdout, expected, "{program}\n{}", run.stderr);
    }
}

/// On rows that name their own fields, `matching` chooses from the fields of each row.
#[test]
fn matching_chooses_the_fields_of_each_row() {
    let json = "{\"id\":1,\"q1\":5,\"tmp_a\":1}\n{\"id\":2,\"q2\":7,\"tmp_b\":3}\n";
    let run = hawk(&["-o", "json", "select { 'id', matching '^q' }"], json);
    assert_eq!(
        run.stdout, "{\"id\":1,\"q1\":5}\n{\"id\":2,\"q2\":7}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-o", "json", "select { 'q1', matching '' }"], json);
    assert_eq!(
        run.stdout, "{\"q1\":5,\"id\":1,\"tmp_a\":1}\n{\"q1\":null,\"id\":2,\"q2\":7,\"tmp_b\":3}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-o", "json", "drop { matching '^tmp_' }"], json);
    assert_eq!(
        run.stdout, "{\"id\":1,\"q1\":5}\n{\"id\":2,\"q2\":7}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-o", "json", "unpivot { matching '^q', name = 'k', value = 'v' }"],
        json,
    );
    assert_eq!(
        run.stdout, "{\"id\":1,\"tmp_a\":1,\"k\":\"q1\",\"v\":5}\n{\"id\":2,\"tmp_b\":3,\"k\":\"q2\",\"v\":7}\n",
        "{}",
        run.stderr
    );
    let error = failure(&["-o", "json", "select { sum(matching '^q') }"], json);
    assert!(error.contains("needs the columns before the first row"), "{error}");
}

/// `matching` is refused where it chooses nothing sensible, and with a bad pattern or
/// template.
#[test]
fn matching_is_refused_where_it_does_not_apply() {
    let csv = "id,q1\n1,2\n";
    for (program, message) in [
        ("distinct { matching '^q' }", "is not allowed here"),
        ("select { matching '(' }", "is not a pattern"),
        (
            "select { sum('q1'):as('x') }",
            "only an aggregate of matching() takes a template",
        ),
        (
            "select { matching '^q':as('{1}') }",
            "which the pattern has no group for",
        ),
    ] {
        let error = failure(&["-i", "csv", program], csv);
        assert!(error.contains(message), "{program}: {error}");
    }
}

/// `summarize` gives a row for each column, with every statistic or the ones named, in
/// a fixed order. A statistic that does not apply to a column is empty.
#[test]
fn summarize_gives_statistics_of_each_column() {
    let csv = "id,price,tag,mixed,when\n1,2.50,a,7,2024-01-01\n2,1.125,b,x,2024-02-01\n3,,a,7.0,\n4,3,a,8,2024-03-01\n";
    let run = hawk(&["-i", "csv", "-o", "csv", "summarize()"], csv);
    assert_eq!(
        run.stdout,
        "column,type,count,nulls,distinct,min,max,mean,stddev,p25,median,p75,mode,minlen,maxlen\n\
         id,integer,4,0,4,1,4,2.5,1.2909944487358056,1.75,2.5,3.25,1,1,1\n\
         price,\"decimal(3), integer\",3,1,3,1.125,3,2.208333333333333333333333333333333,0.9709316831442536,1.8125,2.50,2.75,2.50,1,5\n\
         tag,text,4,0,2,a,b,,,a,a,a,a,1,1\n\
         mixed,\"integer, text, decimal(1)\",4,0,3,7,x,,,,,,7,1,3\n\
         when,text,3,1,3,2024-01-01,2024-03-01,,,2024-01-01,2024-02-01,2024-02-01,2024-01-01,10,10\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-i", "csv", "-o", "csv", "summarize { 'mode', 'type' }"], csv);
    assert_eq!(
        run.stdout,
        "column,type,mode\nid,integer,1\nprice,\"decimal(3), integer\",2.50\ntag,text,a\nmixed,\"integer, text, decimal(1)\",7\nwhen,text,2024-01-01\n",
        "{}",
        run.stderr
    );
    // The mode is the first seen of the most common values.
    let run = hawk(
        &["-i", "csv", "-o", "csv", "summarize { 'mode' }"],
        "x\nb\na\na\nb\nc\n",
    );
    assert_eq!(run.stdout, "column,mode\nx,b\n", "{}", run.stderr);
    // Enough values to be sorted on threads, where `b` and `a` are as common.
    let mut many = String::from("x\n");
    for row in 0..80_000 {
        many.push_str(["b\n", "a\n", "c\n", "a\n", "b\n"][row % 5]);
    }
    let run = hawk(
        &["-i", "csv", "-o", "csv", "summarize { 'distinct', 'mode', 'median' }"],
        &many,
    );
    assert_eq!(run.stdout, "column,distinct,median,mode\nx,3,b,b\n", "{}", run.stderr);
    // Rows that name their own fields give every key seen, in the order first seen.
    let json = "{\"id\":1,\"q1\":5}\n{\"id\":2,\"q2\":7,\"q1\":null}\n";
    let run = hawk(&["-o", "csv", "summarize { 'count', 'nulls' }"], json);
    assert_eq!(
        run.stdout, "column,count,nulls\nid,2,0\nq1,1,1\nq2,1,1\n",
        "{}",
        run.stderr
    );
    // Dates sort as values, which bytes do not cover.
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "select { d = |date(when)| }:summarize { 'min', 'median' }",
        ],
        "when\n2024-03-01\n2024-01-01\n2024-02-01\n",
    );
    assert_eq!(
        run.stdout, "column,min,median\nd,2024-01-01,2024-02-01\n",
        "{}",
        run.stderr
    );
    let error = failure(&["-i", "csv", "summarize { 'avg' }"], csv);
    assert!(error.contains("no statistic called \"avg\""), "{error}");
}

/// `-F` divides the fields of CSV at one character, and CSV is written with the one it
/// was read with unless `-O` says otherwise. Other formats do not take it.
#[test]
fn csv_takes_a_separator() {
    let csv = "a;b\n1;\"x;y\"\n3;4\n";
    let run = hawk(&["-i", "csv", "-F", ";", "-o", "csv", "."], csv);
    assert_eq!(run.stdout, csv, "{}", run.stderr);
    let run = hawk(
        &["-i", "csv", "-F", ";", "-O", ",", "-o", "csv", "select { 'a', 'b' }"],
        csv,
    );
    assert_eq!(run.stdout, "a,b\n1,x;y\n3,4\n", "{}", run.stderr);
    let run = hawk(
        &["-i", "csv", "-F", "\\t", "-o", "json", "--compact", "."],
        "a\tb\n1\t2\n",
    );
    assert_eq!(run.stdout, "{\"a\":1,\"b\":2}\n", "{}", run.stderr);
    // TSV is written with a tab, whatever CSV was read with.
    let run = hawk(&["-i", "csv", "-F", ";", "write { format = 'tsv' }"], csv);
    assert_eq!(run.stdout, "a\tb\n1\tx;y\n3\t4\n", "{}", run.stderr);
    let error = failure(&["-i", "csv", "-F", ";;", "."], csv);
    assert!(error.contains("one character"), "{error}");
    let error = failure(&["-i", "json", "-F", ";", "."], "{\"a\":1}\n");
    assert!(error.contains("applies to CSV, TSV and text only"), "{error}");
}

/// `--comment` leaves out lines that start with its text, before the header row too,
/// but not a line inside a quoted field.
#[test]
fn comment_lines_are_left_out() {
    let csv = "# made by x\n# \"odd\na,b\n1,\"two\n# kept\"\n# skip\n3,4\n";
    let run = hawk(&["-i", "csv", "--comment", "#", "-o", "json", "--compact", "."], csv);
    assert_eq!(
        run.stdout, "{\"a\":1,\"b\":\"two\\n# kept\"}\n{\"a\":3,\"b\":4}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-i", "text", "--comment", "//", "-o", "csv", "{ 1 }"],
        "// a\nb c\n//\nd\n/ e\n",
    );
    assert_eq!(run.stdout, "b\nd\n/\n", "{}", run.stderr);
    let dir = dir("comment_lines_are_left_out");
    let path = file(&dir, "c.csv", csv);
    let program = format!("source('{path}', {{ comment = '#' }}):select {{ n = count() }}");
    let run = hawk(&["-o", "csv", &program], "");
    assert_eq!(run.stdout, "n\n2\n", "{}", run.stderr);
    let error = failure(&["-i", "json", "--comment", "#", "."], "{\"a\":1}\n");
    assert!(error.contains("applies to CSV, TSV and text only"), "{error}");
}

/// A row with more or fewer fields than the columns is counted on standard error, read
/// without a word, or stops the run, by `--ragged`. A missing field is null.
#[test]
fn ragged_rows_warn_by_default() {
    let csv = "a,b,c\n1,2,3\n4,5\n6,7,8,9\n";
    let run = hawk(&["-i", "csv", "-o", "csv", "select { 'a', 'c' }"], csv);
    assert_eq!(run.stdout, "a,c\n1,3\n4,\n6,8\n");
    assert_eq!(
        run.stderr,
        "hawk: warning: standard input: 2 rows have more or fewer fields than the 3 columns (see --ragged)\n"
    );
    let run = hawk(
        &["-i", "csv", "--ragged", "ignore", "-o", "csv", "select { 'a', 'c' }"],
        csv,
    );
    assert_eq!((run.stdout.as_str(), run.stderr.as_str()), ("a,c\n1,3\n4,\n6,8\n", ""));
    let run = hawk(&["-i", "csv", "--ragged", "error", "-o", "csv", "."], csv);
    assert!(!run.success);
    assert!(
        run.stderr
            .contains("standard input: row 2 has 2 fields, and there are 3 columns"),
        "{}",
        run.stderr
    );
    // Without a header row, rows may have any number of fields.
    let run = hawk(&["-i", "csv", "--no-header", "-o", "csv", "."], csv);
    assert_eq!(run.stderr, "");
    // Rows read on threads are counted once each, and the one that stops the run is
    // named as it is a row at a time.
    let dir = dir("ragged_rows_warn_by_default");
    let mut big = String::from("a,b,c\n");
    // The first ragged row is past the first chunk.
    for row in 0..400_000 {
        big.push_str(&match (row >= 100_000, row % 100_000) {
            (true, 7) => format!("{row},x\n"),
            (true, 9) => format!("{row},x,y,z\n"),
            _ => format!("{row},x,y\n"),
        });
    }
    let path = file(&dir, "big.csv", &big);
    for threads in ["1", "4"] {
        let run = hawk(&["-j", threads, "-o", "csv", "select { n = count() }", &path], "");
        assert_eq!(run.stdout, "n\n400000\n", "{}", run.stderr);
        assert!(
            run.stderr.contains(": 6 rows have more or fewer fields"),
            "{}",
            run.stderr
        );
        // Stopped early, it does not say how many, as threads may read past the stop.
        let run = hawk(&["-j", threads, "-o", "csv", "head(100008)", &path], "");
        assert!(run.stderr.contains(": some rows have more or fewer"), "{}", run.stderr);
        let program = format!("source('{path}', {{ ragged = 'error' }})");
        let error = failure(&["-j", threads, "-o", "csv", &program], "");
        assert!(error.contains("row 100008 has 2 fields"), "{error}");
    }
}

/// A file compressed with gzip or zstd is read as what it holds, in the format of its
/// name without `.gz` or `.zst`, and so is standard input.
#[test]
fn compressed_inputs_are_read() {
    use std::io::Write as _;
    let csv = "a,b\n1,2\n";
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(csv.as_bytes()).unwrap();
    let gzip = gzip.finish().unwrap();
    let zstd = zstd::encode_all(csv.as_bytes(), 0).unwrap();
    let dir = dir("compressed_inputs_are_read");
    for (name, bytes) in [("x.csv.gz", &gzip), ("x.csv.zst", &zstd)] {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        let run = hawk(&["-o", "json", "--compact", ".", path.to_str().unwrap()], "");
        assert_eq!(run.stdout, "{\"a\":1,\"b\":2}\n", "{name}: {}", run.stderr);
        let run = hawk_bytes(&["-i", "csv", "-o", "csv", "."], bytes);
        assert_eq!(run.stdout, csv, "{name}: {}", run.stderr);
    }
}

/// `--no-output-header` and `write { header = false }` leave the header row out of CSV,
/// TSV and text.
#[test]
fn output_header_can_be_left_out() {
    let csv = "a,b\n1,2\n";
    let run = hawk(&["-i", "csv", "--no-output-header", "-o", "csv", "."], csv);
    assert_eq!(run.stdout, "1,2\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "write { format = 'tsv', header = false }"], csv);
    assert_eq!(run.stdout, "1\t2\n", "{}", run.stderr);
    let run = hawk(
        &[
            "-i",
            "csv",
            "--no-output-header",
            "write { format = 'csv', header = true }",
        ],
        csv,
    );
    assert_eq!(run.stdout, csv, "{}", run.stderr);
    let run = hawk(
        &["-i", "text", "-H", "--no-output-header", "-o", "text", "."],
        "a b\n1 2\n",
    );
    assert_eq!(run.stdout, "1 2\n", "{}", run.stderr);
}

#[test]
fn drop_leaves_columns_out() {
    let csv = "id,qty,price\n1,20,2\n";
    let run = hawk(&["-i", "csv", "-o", "csv", "drop { 'qty', 3 }"], csv);
    assert_eq!(run.stdout, "id\n1\n", "{}", run.stderr);
    let run = hawk(
        &["-o", "json", "drop { 'tag', 'nosuch' }"],
        "{\"id\":1,\"tag\":\"a\"}\n{\"tag\":\"b\",\"qty\":5}\n",
    );
    assert_eq!(run.stdout, "{\"id\":1}\n{\"qty\":5}\n", "{}", run.stderr);
    let run = hawk(&["drop { 2 }"], "a b c\n");
    assert_eq!(run.stdout, "a c\n", "{}", run.stderr);
    let error = failure(&["-i", "csv", "drop { 'nosuch' }"], csv);
    assert!(error.contains("no column named \"nosuch\""), "{error}");
}

#[test]
fn a_table_is_drawn_in_the_style_asked_for() {
    let input = "id,name\n1,ann\n";
    let run = hawk(&["-i", "csv", "-o", "table", "where 'id'"], input);
    assert_eq!(
        run.stdout,
        "╭────┬──────╮\n│ id │ name │\n┝━━━━┿━━━━━━┥\n│  1 │ ann  │\n╰────┴──────╯\n"
    );
    let run = hawk(
        &["-i", "csv", "-o", "table", "--table-style", "markdown", "where 'id'"],
        input,
    );
    assert_eq!(run.stdout, "| id | name |\n|---:|------|\n|  1 | ann  |\n");
    let run = hawk(&["-i", "csv", "write { format = 'table', style = 'ascii' }"], input);
    assert_eq!(
        run.stdout, "+----+------+\n| id | name |\n+----+------+\n|  1 | ann  |\n+----+------+\n",
        "{}",
        run.stderr
    );
    let error = failure(&["-i", "csv", "write { style = 'round' }"], input);
    assert!(error.contains("the styles are box, ascii, markdown"), "{error}");
}

#[test]
fn the_last_column_of_text_with_a_header_takes_the_rest_of_the_line() {
    let run = hawk(
        &["-H", "-o", "json", "{ 'PID', 'COMMAND' }"],
        "PID COMMAND\n1 /bin/sh -c sleep 5  \n2 init\n3\n",
    );
    assert_eq!(
        run.stdout,
        "{\"PID\":1,\"COMMAND\":\"/bin/sh -c sleep 5\"}\n{\"PID\":2,\"COMMAND\":\"init\"}\n{\"PID\":3,\"COMMAND\":null}\n",
        "{}", run.stderr
    );
    let run = hawk(&["{ 2 }"], "1 /bin/sh -c\n");
    assert_eq!(run.stdout, "/bin/sh\n");
}

#[test]
fn format_turns_each_row_into_text() {
    let csv = "id,customer,qty,price\n1,ann,20,2.5\n2,bob,3,\n";
    let run = hawk(&["-i", "csv", "input:format()"], csv);
    assert_eq!(run.stdout, "1 ann 20 2.5\n2 bob 3 \n", "{}", run.stderr);
    let run = hawk(
        &[
            "-i",
            "csv",
            "where |qty > 5| :format('%-5s bought %3d at %.2f', 'customer', 'qty', |price * 1|)",
        ],
        csv,
    );
    assert_eq!(run.stdout, "ann   bought  20 at 2.50\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "input:format('%s/%s', 2, 'price')"], csv);
    assert_eq!(run.stdout, "ann/2.5\nbob/\n", "{}", run.stderr);
    let run = hawk(&["select { 'c.email' } :format()"], "{\"c\":{\"email\":\"a@b.c\"}}\n");
    assert_eq!(run.stdout, "a@b.c\n", "{}", run.stderr);
    let run = hawk(&["-o", "json", "input:format('%s', 1)"], "a b\n");
    assert_eq!(run.stdout, "[\"a\"]\n", "{}", run.stderr);
    let run = hawk(&["input:format()"], "a   b\n");
    assert_eq!(run.stdout, "a   b\n", "{}", run.stderr);
    let error = failure(&["-i", "csv", "input:format('%d', 'customer')"], csv);
    assert!(error.contains("number expected"), "{error}");
}

#[test]
fn v_gives_the_program_a_name_and_env_reads_the_environment() {
    let csv = "id,qty\n1,20\n2,3\n";
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "-v",
            "min=10",
            "-v",
            "label=007",
            "where |qty >= min| { 'id', tag = |=> label|, kind = |=> type(min)| }",
        ],
        csv,
    );
    assert_eq!(run.stdout, "id,tag,kind\n1,007,number\n", "{}", run.stderr);
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "head(1) { path = |=> env.PATH ~= nil|, none = |=> env.HAWK_NO_SUCH_NAME| }",
        ],
        csv,
    );
    assert_eq!(run.stdout, "path,none\ntrue,\n", "{}", run.stderr);
    let error = failure(&["-v", "1x=2", "{ 1 }"], "a\n");
    assert!(error.contains("expected NAME=VALUE"), "{error}");
}

#[test]
fn text_is_written_with_the_separator_chosen_or_read_with() {
    let input = "root:x:0\nann:x:1000\n";
    let run = hawk(&["-F:", "{ 1, 3 }"], input);
    assert_eq!(run.stdout, "root:0\nann:1000\n", "{}", run.stderr);
    let run = hawk(&["-F:", "-O", "\\t", "{ 1, 3 }"], input);
    assert_eq!(run.stdout, "root\t0\nann\t1000\n", "{}", run.stderr);
    let run = hawk(&["-F:", "select { 1, 3 } :write { separator = ' | ' }"], input);
    assert_eq!(run.stdout, "root | 0\nann | 1000\n", "{}", run.stderr);
    let run = hawk(&["-O", ",", "{ 2, 1 }"], "a b\n");
    assert_eq!(run.stdout, "b,a\n", "{}", run.stderr);
}

#[test]
fn tsv_is_read_and_written() {
    let run = hawk(&["-i", "tsv", "-o", "json", "{ 'b c', 'a' }"], "a\tb c\n1\t2 3\n");
    assert_eq!(run.stdout, "{\"b c\":\"2 3\",\"a\":1}\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "-o", "tsv", "where 'id'"], "id,name\n1,ann lee\n");
    assert_eq!(run.stdout, "id\tname\n1\tann lee\n", "{}", run.stderr);
}

#[test]
fn json_is_indented_when_asked() {
    let input = "{\"a\":1,\"b\":[1,2]}\n";
    let run = hawk(&["--pretty", "where 'a'"], input);
    assert_eq!(
        run.stdout, "{\n  \"a\": 1,\n  \"b\": [\n    1,\n    2\n  ]\n}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["where 'a'"], input);
    assert_eq!(run.stdout, input, "{}", run.stderr);
    let run = hawk(&["select { 'a' } :write { pretty = true }"], input);
    assert_eq!(run.stdout, "{\n  \"a\": 1\n}\n", "{}", run.stderr);
}

#[test]
fn nested_values_have_a_library() {
    let input = "{\"name\":\"ann\",\"c\":{\"email\":\"a@b.c\",\"city\":\"Leeds\"},\"tags\":[\"x\",\"y\",\"x\"],\"n\":[1,[2,[3]]]}\n";
    let run = hawk(
        &["{ j = |json.encode(c)|, k = |keys(c)|, p = |paths(c)|, city = |r => get(r, 'c.city')|, last = |get(tags, '[-1]')| }"],
        input,
    );
    assert_eq!(
        run.stdout,
        "{\"j\":\"{\\\"email\\\":\\\"a@b.c\\\",\\\"city\\\":\\\"Leeds\\\"}\",\"k\":[\"email\",\"city\"],\"p\":[\"email\",\"city\"],\"city\":\"Leeds\",\"last\":\"x\"}\n",
        "{}", run.stderr
    );
    let run = hawk(
        &[
            "{ m = |object.merge(c, { city = 'York', zip = 1 })|, e = |entries({ a = 1 })|, o = |object(entries(c)).city|, \
           w = |walk(c, |v => type(v) == 'string' and #v or v|)|, d = |json.decode('[1,null,{\"a\":[]}]')| }",
        ],
        input,
    );
    assert_eq!(
        run.stdout,
        "{\"m\":{\"email\":\"a@b.c\",\"city\":\"York\",\"zip\":1},\"e\":[{\"key\":\"a\",\"value\":1}],\"o\":\"Leeds\",\"w\":{\"email\":5,\"city\":5},\"d\":[1,null,{\"a\":[]}]}\n",
        "{}", run.stderr
    );
    let run = hawk(
        &["update(function(r) set(r, 'c.geo.lat', 53.8) del(r, 'tags[1]') del(r, 'n') del(r, 'c.email') end)"],
        input,
    );
    assert_eq!(
        run.stdout, "{\"name\":\"ann\",\"c\":{\"city\":\"Leeds\",\"geo\":{\"lat\":53.8}},\"tags\":[\"y\",\"x\"]}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["{ u = |list.unique(tags)|, f = |list.flatten(n)|, f1 = |list.flatten(n, 1)|, s = |list.sum(list.flatten(n))|, \
           m = |list.map(tags, |t => t:upper()|)|, k = |list.filter(tags, |t => t ~= 'x'|)|, sl = |list.slice(tags, 2)|, \
           i = |list.index(tags, 'y')|, c = |list.contains(tags, 'z')|, r = |list.reverse(tags)|, \
           so = |list.sort(tags)|, cc = |list.concat(tags, { 'z' })| }"],
        input,
    );
    assert_eq!(
        run.stdout,
        "{\"u\":[\"x\",\"y\"],\"f\":[1,2,3],\"f1\":[1,2,[3]],\"s\":6,\"m\":[\"X\",\"Y\",\"X\"],\"k\":[\"y\"],\"sl\":[\"y\",\"x\"],\"i\":2,\"c\":false,\"r\":[\"x\",\"y\",\"x\"],\"so\":[\"x\",\"x\",\"y\"],\"cc\":[\"x\",\"y\",\"x\",\"z\"]}\n",
        "{}", run.stderr
    );
    let error = failure(&["{ x = |json.decode('{')| }"], input);
    assert!(error.contains("json.decode"), "{error}");
}

#[test]
fn text_is_divided_by_a_pattern_by_widths_and_into_records() {
    let run = hawk(&["-F", "[0-9]+", "-o", "json", "{ 1, 3 }"], "a1b22c\n");
    assert_eq!(run.stdout, "[\"a\",\"c\"]\n", "{}", run.stderr);
    let run = hawk(&["-F", "\\t", "{ 2, 1 }"], "a\tb c\n");
    assert_eq!(run.stdout, "b c\ta\n", "{}", run.stderr);
    let run = hawk(
        &["--widths", "8,10,4", "-o", "json", "{ 1, 2, 3 }"],
        "ann     2024-01-01  12\nbob lee 2024-02-03   7\n",
    );
    assert_eq!(
        run.stdout, "[\"ann\",\"2024-01-01\",12]\n[\"bob lee\",\"2024-02-03\",7]\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-R", "", "-o", "json", "{ name = 2, age = 4 }"],
        "name: ann\nage: 30\n\n\nname: bob\nage: 41\n",
    );
    assert_eq!(
        run.stdout, "{\"name\":\"ann\",\"age\":30}\n{\"name\":\"bob\",\"age\":41}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-R", ";", "{ 2, 1 }"], "a 1;b 2;\n");
    assert_eq!(run.stdout, "1 a\n2 b\n", "{}", run.stderr);
    let error = failure(&["-F", "||", "{ 1 }"], "a\n");
    assert!(error.contains("matches nothing"), "{error}");
}

#[test]
fn write_sends_each_row_to_the_file_it_names() {
    let dir = dir("write_sends_each_row_to_the_file_it_names");
    let out = dir.display();
    let csv = "id,who,qty\n1,ann,2\n2,bob,5\n3,ann,7\n";
    let run = hawk(&["-i", "csv", &format!("write '{out}/{{who}}.csv'")], csv);
    assert_eq!(run.stdout, "", "{}", run.stderr);
    assert_eq!(
        fs::read_to_string(dir.join("ann.csv")).unwrap(),
        "id,who,qty\n1,ann,2\n3,ann,7\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("bob.csv")).unwrap(),
        "id,who,qty\n2,bob,5\n"
    );
    let program = format!("where |qty > 2| :write |'{out}/' .. who:upper() .. '.json'|");
    let run = hawk(&["-i", "csv", &program], csv);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        fs::read_to_string(dir.join("ANN.json")).unwrap(),
        "{\"id\":3,\"who\":\"ann\",\"qty\":7}\n"
    );
    // More files than are held open at once: a file come back to is added to.
    let lines: String = (1..=300).map(|n| format!("{n} {}\n", n % 100)).collect();
    let run = hawk(&[&format!("write('{out}/n{{2}}.csv', {{ format = 'csv' }})")], &lines);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(fs::read_to_string(dir.join("n7.csv")).unwrap(), "7,7\n107,7\n207,7\n");
    let error = failure(&["-i", "csv", &format!("write '{out}/{{nosuch}}.csv'")], csv);
    assert!(error.contains("no column named \"nosuch\""), "{error}");
}

#[test]
fn format_names_columns_in_braces() {
    let run = hawk(
        &["-i", "csv", "input:format('{who} has {qty} (100%)')"],
        "who,qty\nann,2\n",
    );
    assert_eq!(run.stdout, "ann has 2 (100%)\n", "{}", run.stderr);
    let run = hawk(&["input:format('{2}-{1}')"], "a b\n");
    assert_eq!(run.stdout, "b-a\n", "{}", run.stderr);
}

#[test]
fn between_passes_rows_from_one_condition_to_another() {
    let input = "a\nSTART\nb\nEND\nc\nSTART x END\nd\nSTART\ne\n";
    let run = hawk(
        &["between(|r => matches(r[0], 'START')|, |r => matches(r[0], 'END')|)"],
        input,
    );
    assert_eq!(run.stdout, "START\nb\nEND\nSTART x END\nSTART\ne\n", "{}", run.stderr);
    let run = hawk(&["input:between('r[1] == 2', 'r[1] == 3') { 1 }"], "1\n2\n3\n4\n");
    assert_eq!(run.stdout, "2\n3\n", "{}", run.stderr);
}

#[test]
fn scan_gives_every_match() {
    let run = hawk(
        &["{ n = |scan(t, '[0-9]+')|, p = |scan(t, '([a-z])([0-9])')|, one = |scan(t, '([a-z])[0-9]')|, none = |scan(t, 'z')| }"],
        "{\"t\":\"a1 b22\"}\n",
    );
    assert_eq!(
        run.stdout, "{\"n\":[\"1\",\"22\"],\"p\":[[\"a\",\"1\"],[\"b\",\"2\"]],\"one\":[\"a\",\"b\"],\"none\":[]}\n",
        "{}",
        run.stderr
    );
}

#[test]
fn keys_are_sorted_when_asked() {
    let input = "{\"b\":{\"z\":1,\"a\":[{\"y\":1,\"x\":2}]},\"a\":1}\n";
    let run = hawk(&["-S", "where 'a'"], input);
    assert_eq!(
        run.stdout, "{\"a\":1,\"b\":{\"a\":[{\"x\":2,\"y\":1}],\"z\":1}}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-S", "-o", "yaml", "{ 'b.z', 'a' }"], input);
    assert_eq!(run.stdout, "- a: 1\n  z: 1\n", "{}", run.stderr);
}

#[test]
fn json_is_coloured_when_asked() {
    let input = "{\"a\":\"x\",\"n\":[1,null,true],\"e\":{}}\n";
    let run = hawk(&["--color", "always", "where 'a'"], input);
    assert_eq!(
        run.stdout,
        "{\u{1b}[1;34m\"a\"\u{1b}[0m:\u{1b}[32m\"x\"\u{1b}[0m,\u{1b}[1;34m\"n\"\u{1b}[0m:[\u{1b}[36m1\u{1b}[0m,\u{1b}[90mnull\u{1b}[0m,\u{1b}[33mtrue\u{1b}[0m],\u{1b}[1;34m\"e\"\u{1b}[0m:{}}\n",
        "{}", run.stderr
    );
    let run = hawk(&["--color", "always", "--pretty", "{ 'a' }"], input);
    assert_eq!(
        run.stdout, "{\n  \u{1b}[1;34m\"a\"\u{1b}[0m: \u{1b}[32m\"x\"\u{1b}[0m\n}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["where 'a'"], input);
    assert_eq!(run.stdout, input, "{}", run.stderr);
}

#[test]
fn exit_status_tells_whether_there_was_a_result() {
    let input = "{\"a\":1,\"b\":null}\n";
    assert_eq!(hawk(&["-e", "where |a == 1|"], input).code, Some(0));
    assert_eq!(hawk(&["-e", "where |a == 2|"], input).code, Some(1));
    assert_eq!(hawk(&["-e", "{ 'b' }"], input).code, Some(1));
    assert_eq!(hawk(&["-e", "{ x = |a == 2| }"], input).code, Some(1));
    assert_eq!(hawk(&["where |a == 2|"], input).code, Some(0));
}

#[test]
fn a_program_returning_values_prints_them() {
    assert_eq!(hawk(&["-i", "csv", "42"], ORDERS).stdout, "42\n");
    let run = hawk(&["return 1 + 2"], "");
    assert_eq!((run.stdout.as_str(), run.code), ("3\n", Some(0)));
    assert_eq!(hawk(&["return 'hi', 1.5, nil"], "").stdout, "hi\t1.5\tnil\n");
    assert_eq!(hawk(&["-e", "return true"], "").code, Some(0));
    assert_eq!(hawk(&["-e", "return false"], "").code, Some(1));
    let run = hawk(&["return input, 1"], "");
    assert!(run.stderr.contains("aggregates, alone"), "{}", run.stderr);
    let returned = hawk(&["-i", "csv", "-o", "csv", "return sum('qty'), count()"], ORDERS);
    let selected = hawk(&["-i", "csv", "-o", "csv", "{ sum('qty'), count() }"], ORDERS);
    assert_eq!((returned.stdout.as_str(), selected.stdout.as_str()), ("7,4\n", "7,4\n"));
    assert!(!hawk(&["return sum('qty'), 1"], "").success);
}

#[test]
fn numbers_with_a_point_are_decimals() {
    let csv = "a,b,n\n0.1,0.2,3\n1.10,2.5,4\n";
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "{ 'a', s = |a + b|, p = |b * n|, t = |a * 0.1|, f = |n / 4| }",
        ],
        csv,
    );
    assert_eq!(
        run.stdout, "a,s,p,t,f\n0.1,0.3,0.6,0.01,0.75\n1.10,3.60,10.0,0.110,1\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "json",
            "{ s = sum('a'), a = avg('b'), m = max('b') }",
        ],
        csv,
    );
    assert_eq!(run.stdout, "{\"s\":1.20,\"a\":1.35,\"m\":2.5}\n", "{}", run.stderr);
    let json = "{\"a\":1.10,\"b\":0.1,\"c\":1e3,\"d\":12345678901234567890,\"e\":0.123456789012345678901234567890}\n";
    let run = hawk(&["{ 'a', 'c', 'd', 'e', s = |a + b| }"], json);
    assert_eq!(
        run.stdout,
        "{\"a\":1.10,\"c\":1000.0,\"d\":12345678901234567890,\"e\":0.123456789012345678901234567890,\"s\":1.20}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-o", "yaml", "{ s = |a + b| }"], json);
    assert_eq!(run.stdout, "- s: 1.20\n", "{}", run.stderr);
}

#[test]
fn decimals_work_with_operators_and_lua_functions() {
    let program = "{ q = |v // 2|, r = |v % 2|, nr = |-v % 2|, sq = |v ^ 2|, root = |decimal(4) ^ 0.5|, \
        fl = |math.floor(v)|, f = |string.format('%.1f', v)|, n = |math.type(tonumber(v // 1))|, \
        third = |1 / decimal(3)|, eq = |v == 7.25|, lt = |v < 8| }";
    let run = hawk(&["-i", "csv", "-o", "json", program], "v\n7.25\n");
    assert_eq!(
        run.stdout,
        "{\"q\":3,\"r\":1.25,\"nr\":0.75,\"sq\":52.5625,\"root\":2.0,\"fl\":7,\"f\":\"7.2\",\"n\":\"integer\",\
         \"third\":0.3333333333333333333333333333333333,\"eq\":true,\"lt\":true}\n",
        "{}",
        run.stderr
    );
    assert!(failure(&["-i", "csv", "{ x = |v // 0| }"], "v\n7.25\n").contains("cannot work out 7.25 // 0"));
}

#[test]
fn numbers_of_every_kind_group_and_sort_together() {
    let run = hawk(
        &["-i", "csv", "-o", "csv", "{ 'code', n = count() }"],
        "code\n7\n7.0\n7.00\n7e0\nx\n",
    );
    assert_eq!(run.stdout, "code,n\n7,4\nx,1\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "-o", "csv", "sort { 'v' }"], "v\nx\n9\n1.5\n1e1\n");
    assert_eq!(run.stdout, "v\n1.5\n9\n1e1\nx\n", "{}", run.stderr);
}

#[test]
fn a_rows_path_crosses_arrays_and_objects() {
    let json = "{\"data\":[{\"id\":1,\"items\":[{\"p\":1},{\"p\":2}]},{\"id\":2,\"items\":[{\"p\":3}]}],\
        \"users\":{\"u1\":{\"n\":1},\"u2\":{\"n\":2}},\"tags\":{\"a\":1},\"nums\":[1,2]}";
    let rows = |path: &str, options: &str| hawk(&[&format!("source('-', {{ rows = '{path}'{options} }})")], json);
    assert_eq!(rows("data[].items[]", "").stdout, "{\"p\":1}\n{\"p\":2}\n{\"p\":3}\n");
    assert_eq!(
        rows("users.*", "").stdout,
        "{\"key\":\"u1\",\"n\":1}\n{\"key\":\"u2\",\"n\":2}\n"
    );
    assert_eq!(
        rows("users.*", ", key = 'id'").stdout,
        "{\"id\":\"u1\",\"n\":1}\n{\"id\":\"u2\",\"n\":2}\n"
    );
    assert_eq!(rows("tags.*", "").stdout, "{\"key\":\"a\",\"value\":1}\n");
    assert_eq!(rows("nums[]", "").stdout, "[1]\n[2]\n");
    assert_eq!(rows("nums", "").stdout, "[1,2]\n");
    assert!(rows("data.items", "")
        .stderr
        .contains("expected an object with the key \"items\", found an array"));
    assert!(rows("users[]", "")
        .stderr
        .contains("expected an array, found an object"));
    assert!(rows("a..b", "").stderr.contains("bad \"rows\" path"));
    let clash = hawk(
        &["source('-', { rows = 'users.*' })"],
        "{\"users\":{\"u1\":{\"key\":1}}}",
    );
    assert!(
        clash.stderr.contains("already has a field called \"key\""),
        "{}",
        clash.stderr
    );
    let yaml = "users:\n  u1: {n: 1}\ndata:\n  - items: [{p: 1}, {p: 2}]\n";
    let run = hawk(
        &["-o", "json", "source('-', { format = 'yaml', rows = 'users.*' })"],
        yaml,
    );
    assert_eq!(run.stdout, "{\"key\":\"u1\",\"n\":1}\n", "{}", run.stderr);
    let run = hawk(
        &[
            "-o",
            "json",
            "source('-', { format = 'yaml', rows = 'data[].items[]' })",
        ],
        yaml,
    );
    assert_eq!(run.stdout, "{\"p\":1}\n{\"p\":2}\n", "{}", run.stderr);
}

#[test]
fn head_ends_the_reading_of_the_input() {
    // The rows after the first are not valid, and are never read.
    let run = hawk(&["-i", "json", "head(1)"], "{\"a\":1}\n{oops\n");
    assert_eq!(run.stdout, "{\"a\":1}\n", "{}", run.stderr);
    let run = hawk(
        &["-i", "json", "where |a > 1| :head(1) { 'a' }"],
        "{\"a\":1}\n{\"a\":2}\n{oops\n",
    );
    assert_eq!(run.stdout, "{\"a\":2}\n", "{}", run.stderr);
    let run = hawk(
        &["source('-', { format = 'json', rows = 'r[]' }) :head(1)"],
        "{\"r\":[{\"a\":1},{oops",
    );
    assert_eq!(run.stdout, "{\"a\":1}\n", "{}", run.stderr);
    // An aggregate of the same stream needs every row, so the input is read to its end.
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "input:head(1):write() input:select { n = count() }:write()",
        ],
        "a\n1\n2\n3\n",
    );
    assert_eq!(run.stdout, "a\n1\nn\n3\n", "{}", run.stderr);
    let program = "n = 0 return match(|a > 0|)(function(r) n = n + 1 return r end) :head(1) \
        :finish(function() print('seen ' .. n) end)";
    let run = hawk(&["-i", "csv", "-o", "csv", program], "a\n1\n2\n3\n");
    assert_eq!(run.stdout, "a\n1\nseen 3\n", "{}", run.stderr);
}

#[test]
fn a_sort_before_head_gives_the_same_rows_as_a_full_sort() {
    let rows: String = (0..5000).map(|n| format!("{},{}\n", (n * 7919) % 1000, n)).collect();
    let csv = format!("k,n\n{rows}");
    let top = hawk(&["-i", "csv", "-o", "csv", "sort { 'k', desc 'n' } :head(7)"], &csv);
    let all = hawk(&["-i", "csv", "-o", "csv", "sort { 'k', desc 'n' }"], &csv);
    let first: String = all.stdout.lines().take(8).map(|line| format!("{line}\n")).collect();
    assert_eq!(top.stdout, first, "{}", top.stderr);
    // Rows equal in the key keep their input order.
    let tied = hawk(
        &["-i", "csv", "-o", "csv", "sort { 'k' } :head(3)"],
        "k,n\n1,a\n0,b\n1,c\n0,d\n0,e\n",
    );
    assert_eq!(tied.stdout, "k,n\n0,b\n0,d\n0,e\n", "{}", tied.stderr);
}

#[test]
fn a_dot_or_no_program_passes_the_input_on() {
    let json = "{\"a\":1}\n";
    assert_eq!(hawk(&["."], json).stdout, json);
    assert_eq!(hawk(&[" . "], json).stdout, json);
    assert_eq!(hawk(&[], json).stdout, json);
    assert_eq!(hawk(&["-i", "csv", "-o", "json"], "a\n1\n").stdout, json);
}

#[test]
fn yaml_is_coloured_when_asked() {
    let yaml = "a: \"x: y\"\nb: |\n  one\n  k: v\nc: [1, null, true]\n\"k: 1\": {}\n";
    let run = hawk(&["-i", "yaml", "--color", "always", "."], yaml);
    let (key, text, number, bool, null, reset) = (
        "\u{1b}[1;34m",
        "\u{1b}[32m",
        "\u{1b}[36m",
        "\u{1b}[33m",
        "\u{1b}[90m",
        "\u{1b}[0m",
    );
    let expected = format!(
        "{key}a{reset}: {text}\"x: y\"{reset}\n{key}b{reset}: |\n  {text}one{reset}\n  {text}k: v{reset}\n\
         {key}c{reset}:\n- {number}1{reset}\n- {null}null{reset}\n- {bool}true{reset}\n{key}\"k: 1\"{reset}: {{}}\n"
    );
    assert_eq!(run.stdout, expected, "{}", run.stderr);
    // Without the colour the text is what it was.
    let plain = hawk(&["-i", "yaml", "."], yaml);
    assert_eq!(
        run.stdout
            .replace(key, "")
            .replace(text, "")
            .replace(number, "")
            .replace(bool, "")
            .replace(null, "")
            .replace(reset, ""),
        plain.stdout
    );
}

#[test]
fn a_yaml_file_of_mappings_is_written_as_documents() {
    let one = "name: api\nports:\n- 80\n";
    assert_eq!(hawk(&["-i", "yaml", "."], one).stdout, one);
    let two = "kind: A\n---\nkind: B\n";
    assert_eq!(hawk(&["-i", "yaml", "."], two).stdout, two);
    assert_eq!(hawk(&["-i", "yaml", "where |kind == 'B'|"], two).stdout, "kind: B\n");
    assert_eq!(hawk(&["-i", "yaml", "where |kind == 'C'|"], two).stdout, "");
    // A sequence stays a sequence, and so do the rows that a path leads to.
    assert_eq!(hawk(&["-i", "yaml", "."], "- a: 1\n").stdout, "- a: 1\n");
    let run = hawk(
        &["source('-', { format = 'yaml', rows = 'items' })"],
        "items: [{a: 1}]\n",
    );
    assert_eq!(run.stdout, "- a: 1\n", "{}", run.stderr);
}

/// Runs `program` on a file that holds `text`, with `{}` in the program standing for
/// the file, and gives what the file then holds and what the run wrote to stderr.
fn edit_yaml(test: &str, text: &str, program: &str) -> (String, String) {
    let dir = dir(test);
    let path = file(&dir, "in.yaml", text);
    let run = hawk(&[&program.replace("{}", &path), &path], "");
    assert_eq!(run.stdout, "", "{}", run.stderr);
    (fs::read_to_string(&path).unwrap(), run.stderr)
}

const MANIFESTS: &str = "# The api.
kind: Deployment
metadata:
  name: api          # matches the Service
  labels: {app: api,   tier: backend}
spec:
  replicas: 3   # scaled by hand

  image: \"api:1.4\"
  env:
    - name: LEVEL
      value: info
    # set by the store
    - name: TOKEN
      value: 'abc'
---
# The Service.
kind: Service
spec:
  port: 80
";

#[test]
fn a_yaml_file_written_back_keeps_what_was_not_changed() {
    let program = "update(function(r) if r.kind == 'Deployment' then
        r.spec.replicas = 5; r.spec.image = 'api:1.5'; r.metadata.labels.team = 'core'
        r.spec.env[2].value = 'it\\'s'; r.spec.strategy = { type = 'Rolling' }; table.remove(r.spec.env, 1)
    end end):write('{}')";
    let (text, stderr) = edit_yaml("yaml_edit", MANIFESTS, program);
    let expected = MANIFESTS
        .replace("replicas: 3 ", "replicas: 5 ")
        .replace("\"api:1.4\"", "\"api:1.5\"")
        .replace("tier: backend}", "tier: backend,   team: core}")
        .replace("    - name: LEVEL\n      value: info\n", "")
        .replace("'abc'\n", "'it''s'\n  strategy:\n    type: Rolling\n");
    assert_eq!(text, expected, "{stderr}");
    assert_eq!(stderr, "");
    // A run that changes nothing leaves the file as it is.
    let (text, _) = edit_yaml("yaml_edit_none", MANIFESTS, "write('{}')");
    assert_eq!(text, MANIFESTS);
}

#[test]
fn documents_and_items_are_removed_from_a_yaml_file() {
    let (text, stderr) = edit_yaml(
        "yaml_edit_documents",
        MANIFESTS,
        "where(|kind == 'Service'|):write('{}')",
    );
    assert_eq!(
        text, "---\n# The Service.\nkind: Service\nspec:\n  port: 80\n",
        "{stderr}"
    );
    let list = "# ids\n- {id: 1, n: a}   # one\n- {id: 2, n: b}   # two\n- {id: 3, n: c}   # three\n";
    let (text, stderr) = edit_yaml(
        "yaml_edit_items",
        list,
        "where(|id ~= 2|):update({ id = |id * 10| }):write('{}')",
    );
    assert_eq!(
        text, "# ids\n- {id: 10, n: a}   # one\n- {id: 30, n: c}   # three\n",
        "{stderr}"
    );
}

#[test]
fn a_change_to_a_value_with_an_anchor_shows_through_its_aliases() {
    let yaml = "base: &base\n  timeout: 30   # seconds\nweb:\n  <<: *base\n  port: 80\nall: *base\n";
    let (text, stderr) = edit_yaml(
        "yaml_edit_anchor",
        yaml,
        "update(function(r) r.base.timeout = 60 end):write('{}')",
    );
    assert_eq!(text, yaml.replace("30", "60"), "{stderr}");
    // A key that a merge brings in is set beside the merge.
    let (text, stderr) = edit_yaml(
        "yaml_edit_merge",
        yaml,
        "update(function(r) r.web.timeout = 5 end):write('{}')",
    );
    assert_eq!(
        text,
        yaml.replace("  port: 80\n", "  port: 80\n  timeout: 5\n"),
        "{stderr}"
    );
}

#[test]
fn a_yaml_file_that_cannot_be_edited_is_written_again_with_a_warning() {
    let list = "# ids\n- id: 1   # one\n- id: 2\n";
    let (text, stderr) = edit_yaml("yaml_edit_sorted", list, "sort({ desc 'id' }):write('{}')");
    assert_eq!(text, "- id: 2\n- id: 1\n");
    assert!(stderr.contains("written again without its comments"), "{stderr}");
    // A part put in another order is written again, and the rest is kept.
    let nested = "# top\nports: [80, 443]   # open\nname: x   # kept\n";
    let program = "update(function(r) r.ports = { 443, 80 } end):write('{}')";
    let (text, stderr) = edit_yaml("yaml_edit_part", nested, program);
    assert_eq!(
        text, "# top\nports:   # open\n  - 443\n  - 80\nname: x   # kept\n",
        "{stderr}"
    );
    assert_eq!(stderr, "");
}

const CARGO: &str = "# The package.
[package]
name = \"demo\"      # the crate name
version = \"0.1.0\"
authors = [\"a\", \"b\"]   # two
released = 2024-03-01
price = 1.10

[dependencies]
serde = { version = \"1\", features = [\"derive\"] }   # for json

# Binaries
[[bin]]
name = \"one\"   # first

[[bin]]
name = \"two\"
";

#[test]
fn toml_is_read_and_written() {
    let run = hawk(
        &[
            "-i",
            "toml",
            "-o",
            "json",
            "{ name = |package.name|, on = |package.released|, n = |#bin| }",
        ],
        CARGO,
    );
    assert_eq!(
        run.stdout, "{\"name\":\"demo\",\"on\":\"2024-03-01\",\"n\":2}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-o", "csv", "source('-', { format = 'toml', rows = 'bin' })"], CARGO);
    assert_eq!(run.stdout, "name\none\ntwo\n", "{}", run.stderr);
    // A row is a document: tables under headers, a null left out, and text from CSV
    // as the number it reads as.
    let run = hawk(
        &["-i", "json", "-o", "toml", "."],
        r#"{"a":{"b":{"c":1.50}},"n":null,"l":[{"x":1}],"s":"t"}"#,
    );
    assert_eq!(
        run.stdout, "s = \"t\"\n\n[a.b]\nc = 1.50\n\n[[l]]\nx = 1\n",
        "{}",
        run.stderr
    );
    assert_eq!(
        hawk(&["-i", "csv", "-o", "toml", "."], "a,b\n1,x\n").stdout,
        "a = 1\nb = \"x\"\n"
    );
    let error = failure(&["-i", "csv", "-o", "toml", "."], "a\n1\n2\n");
    assert!(error.contains("TOML holds one table"), "{error}");
}

#[test]
fn a_toml_file_written_back_keeps_what_was_not_changed() {
    let dir = dir("toml_edit");
    let path = file(&dir, "Cargo.toml", CARGO);
    let program = "update(function(r)
        r.package.version = '0.2.0'; r.package.authors[2] = 'c'; r.dependencies.serde.version = '2'
        r.dependencies.regex = '1'; r.bin[2].name = 'zwei'; r.package.price = nil
        r.profile = { release = { lto = true } }
    end):write('{}')";
    let run = hawk(&[&program.replace("{}", &path), &path], "");
    let expected = CARGO
        .replace("\"0.1.0\"", "\"0.2.0\"")
        .replace("[\"a\", \"b\"]", "[\"a\", \"c\"]")
        .replace("version = \"1\"", "version = \"2\"")
        .replace("# for json\n", "# for json\nregex = \"1\"\n")
        .replace("price = 1.10\n", "")
        .replace("name = \"two\"\n", "name = \"zwei\"\n\n[profile.release]\nlto = true\n");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected, "{}", run.stderr);
    assert_eq!(run.stderr, "");
}

#[test]
fn logfmt_is_read_and_written() {
    let lines = "level=info msg=\"it works\" took=3 ok\nlevel=error msg=\"a \\\"b\\\"\" took=40 user=\n";
    let run = hawk(&["-i", "logfmt", "-o", "json", "."], lines);
    assert_eq!(
        run.stdout,
        "{\"level\":\"info\",\"msg\":\"it works\",\"took\":3,\"ok\":true}\n\
         {\"level\":\"error\",\"msg\":\"a \\\"b\\\"\",\"took\":40,\"user\":null}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-i", "logfmt", "where(|took > 5|)"], lines);
    assert_eq!(
        run.stdout, "level=error msg=\"a \\\"b\\\"\" took=40 user=\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-o", "logfmt", "."], r#"{"a":"x y","b":[1,2],"d":1.50}"#);
    assert_eq!(run.stdout, "a=\"x y\" b=[1,2] d=1.50\n", "{}", run.stderr);
}

const DOTENV: &str = "# database
export DB_HOST=localhost
DB_PORT=5432   # default
NAME=\"my app\"
KEY='a#b'
MULTI=\"line one
line two\"
EMPTY=
";

#[test]
fn an_env_file_is_one_row_and_is_edited_in_place() {
    let dir = dir("env");
    let path = file(&dir, ".env", DOTENV);
    let run = hawk(&["-o", "json", ".", &path], "");
    assert_eq!(
        run.stdout,
        "{\"DB_HOST\":\"localhost\",\"DB_PORT\":5432,\"NAME\":\"my app\",\"KEY\":\"a#b\",\
         \"MULTI\":\"line one\\nline two\",\"EMPTY\":\"\"}\n",
        "{}",
        run.stderr
    );
    let program = format!("update(function(r) r.DB_HOST = 'db'; r.NEW = 'x y'; r.KEY = nil end):write('{path}')");
    let run = hawk(&[&program, &path], "");
    let expected = DOTENV
        .replace("DB_HOST=localhost", "DB_HOST=db")
        .replace("KEY='a#b'\n", "")
        + "NEW=\"x y\"\n";
    assert_eq!(fs::read_to_string(&path).unwrap(), expected, "{}", run.stderr);
    let error = failure(&["-i", "csv", "-o", "env", "."], "a\n1\n2\n");
    assert!(error.contains("holds one row"), "{error}");
}

#[test]
fn a_properties_file_is_one_row_with_dotted_keys_as_paths() {
    let text =
        "# settings\ndb.host = localhost\ndb.port: 5432\ngreeting=Hello \\\n    World\n! other\npath=c:\\\\temp\n";
    let dir = dir("properties");
    let path = file(&dir, "app.properties", text);
    let run = hawk(&["-o", "json", ".", &path], "");
    assert_eq!(
        run.stdout,
        "{\"db\":{\"host\":\"localhost\",\"port\":5432},\"greeting\":\"Hello World\",\"path\":\"c:\\\\temp\"}\n",
        "{}",
        run.stderr
    );
    let program = format!("update(function(r) r.db.port = 1; r.db.user = 'me' end):write('{path}')");
    let run = hawk(&[&program, &path], "");
    let expected = text.replace("db.port: 5432", "db.port=1") + "db.user=me\n";
    assert_eq!(fs::read_to_string(&path).unwrap(), expected, "{}", run.stderr);
    let run = hawk(
        &["-o", "properties", "."],
        r#"{"a":{"b":[1,{"c":"x y"}]},"k e y":" v"}"#,
    );
    assert_eq!(run.stdout, "a.b.0=1\na.b.1.c=x y\nk\\ e\\ y=\\ v\n", "{}", run.stderr);
}

/// An error the program raises is given with where it was raised, without Lua's stack
/// traceback.
#[test]
fn an_error_is_given_without_a_traceback() {
    let error = failure(&["error('boom')"], "");
    assert_eq!(error, "hawk: runtime error: program:1: boom\n");
}

/// A quote that opens a field and is never closed would make the rest of the input one
/// field, so it is an error that names its line, whether the input is read on one thread
/// or in chunks on several. Quotes that close, are doubled or are text read as before.
#[test]
fn a_quoted_field_never_closed_is_an_error() {
    let error = failure(&["-i", "csv", "."], "a,b\n1,x\n2,\"open\n3,y\n");
    assert!(
        error.contains("standard input: the quoted field that opens on line 3 is never closed"),
        "{error}"
    );
    let fine = "a,b\n1,ab\"c\n2,\"x \"\"y\"\"\"\n3,\"two\nlines\"\n4,\"a\"x\"\n";
    let run = hawk(&["-i", "csv", "-o", "json", "."], fine);
    assert_eq!(
        run.stdout,
        "{\"a\":1,\"b\":\"ab\\\"c\"}\n{\"a\":2,\"b\":\"x \\\"y\\\"\"}\n{\"a\":3,\"b\":\"two\\nlines\"}\n{\"a\":4,\"b\":\"ax\\\"\"}\n",
        "{}",
        run.stderr
    );
    let dir = dir("quoted_field_never_closed");
    let mut big = String::from("a,b\n");
    for row in 0..400_000 {
        big.push_str(&format!("{row},x\n"));
        if row == 300_000 {
            big.push_str("9,\"open\n");
        }
    }
    let path = file(&dir, "big.csv", &big);
    for threads in ["1", "4"] {
        let error = failure(&["-j", threads, "select { n = count() }", &path], "");
        assert!(
            error.contains("the quoted field that opens on line 300003 is never closed"),
            "{threads}: {error}"
        );
    }
}

/// `tests/data/damaged.parquet` has a page coded with a dictionary that its column chunk
/// does not have, which makes the `parquet` crate panic as it reads it.
#[test]
fn a_damaged_parquet_file_is_an_error() {
    let damaged = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/damaged.parquet");
    let run = hawk(&["-o", "csv", ".", damaged], "");
    assert!(!run.success);
    assert_eq!(run.code, Some(1));
    assert!(run.stderr.contains("hawk: cannot read "), "{}", run.stderr);
}

/// `tests/data/book.xlsx` has a sheet `Orders` of three rows, one after an empty row,
/// with a date, a datetime, a boolean and a formula that has no stored value, and a
/// sheet `People`.
#[test]
fn a_sheet_of_a_spreadsheet_is_read() {
    let book = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/book.xlsx");
    let run = hawk(
        &[
            "-o",
            "json",
            "{ 'id', 'price', 'qty', 'when', 'at', 'paid', year = |when and when.year| }",
            book,
        ],
        "",
    );
    assert_eq!(
        run.stdout,
        "{\"id\":1,\"price\":1.5,\"qty\":2,\"when\":\"2024-03-01\",\"at\":\"2024-03-01T12:30:00\",\"paid\":true,\"year\":2024}\n\
         {\"id\":2,\"price\":20,\"qty\":null,\"when\":\"2024-03-02\",\"at\":null,\"paid\":false,\"year\":2024}\n\
         {\"id\":3,\"price\":0.1,\"qty\":1,\"when\":null,\"at\":null,\"paid\":null,\"year\":null}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["--table", "People", "-o", "csv", ".", book], "");
    assert_eq!(run.stdout, "name,age\nann,30\n", "{}", run.stderr);
    let error = failure(&["--table", "Nope", ".", book], "");
    assert!(error.contains("its sheets are Orders, People"), "{error}");
    let error = failure(&["-o", "xlsx", "."], "{}");
    assert!(error.contains("invalid value 'xlsx'"), "{error}");
}

#[test]
fn parquet_is_written_and_read_back_with_its_types() {
    let dir = dir("parquet");
    let out = dir.join("o.parquet").to_str().unwrap().to_string();
    let csv = "id,name,price,qty,day,x\n1,ann,1.50,2,2024-03-01,1\n2,bob,20,,2024-03-02,2.5e0\n3,,0.125,1,,\n";
    let program = format!(
        "update({{ day = |day and date(day)|, at = |day and timestamp(tostring(day) .. 'T10:00:00Z')|, \
         tags = |{{id, name}}| }}):write('{out}')"
    );
    let run = hawk(&["-i", "csv", &program], csv);
    assert_eq!(run.stderr, "");
    // Each value reads back as it was: untyped text as its text, and a list as a list.
    let run = hawk(&["-o", "json", ".", &out], "");
    assert_eq!(
        run.stdout,
        "{\"id\":1,\"name\":\"ann\",\"price\":1.50,\"qty\":2,\"day\":\"2024-03-01\",\"x\":1,\
         \"at\":\"2024-03-01T10:00:00Z\",\"tags\":[1,\"ann\"]}\n\
         {\"id\":2,\"name\":\"bob\",\"price\":20,\"qty\":null,\"day\":\"2024-03-02\",\"x\":2.5,\
         \"at\":\"2024-03-02T10:00:00Z\",\"tags\":[2,\"bob\"]}\n\
         {\"id\":3,\"name\":null,\"price\":0.125,\"qty\":1,\"day\":null,\"x\":null,\"at\":null,\"tags\":[3]}\n",
        "{}",
        run.stderr
    );
    // The types are kept: a date has a year, and a decimal adds exactly.
    let run = hawk(&["{ total = sum('price'), year = max(|day and day.year|) }", &out], "");
    assert_eq!(run.stdout, "total,year\n21.625,2024\n", "{}", run.stderr);
    let error = failure(&["-i", "parquet", "."], "");
    assert!(error.contains("read from a file"), "{error}");
}

/// Writing Parquet and reading it back gives what was written, and other tools see
/// a type for each column where one fits all its values.
#[test]
fn parquet_keeps_values_as_they_were() {
    let dir = dir("parquet-kept");
    let out = dir.join("o.parquet").to_str().unwrap().to_string();
    // Untyped: `id` prints back as whole numbers and `price` as decimals of one
    // scale, so they are typed in the file. The rest is kept as text.
    let csv = "id,price,code,neg,sci,mixed\n10,1.50,007,-0.00,1e3,5\n2,2.25,012,1.10,2e3,x\n";
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], csv);
    assert_eq!(run.stderr, "");
    let run = hawk(&["-o", "csv", ".", &out], "");
    assert_eq!(run.stdout, csv, "{}", run.stderr);
    let run = hawk(&["-o", "json", "where(|sci > 1500|)", &out], "");
    assert_eq!(
        run.stdout, "{\"id\":2,\"price\":2.25,\"code\":\"012\",\"neg\":1.10,\"sci\":2000.0,\"mixed\":\"x\"}\n",
        "{}",
        run.stderr
    );
    // Typed: decimals take the largest scale, and a column of several kinds keeps each.
    let json = "{\"a\":1,\"m\":1,\"d\":1.5,\"o\":{\"x\":[1,2.50]}}\n{\"a\":2,\"m\":\"two\",\"d\":2.25,\"o\":null}\n";
    let run = hawk(&["-i", "json", &format!("write('{out}')")], json);
    assert_eq!(run.stderr, "");
    let run = hawk(&["-o", "json", ".", &out], "");
    assert_eq!(
        run.stdout,
        "{\"a\":1,\"m\":1,\"d\":1.50,\"o\":{\"x\":[1,2.50]}}\n{\"a\":2,\"m\":\"two\",\"d\":2.25,\"o\":null}\n",
        "{}",
        run.stderr
    );
}

const ORDERS_XML: &str = "<?xml version=\"1.0\"?>
<!-- orders -->
<orders region=\"eu\">
  <order id=\"7\">
    <customer>ann &amp; co</customer>
    <item sku=\"a1\">2</item>
    <item sku=\"b2\">1</item>
    <note><![CDATA[a < b]]></note>
    <empty/>
  </order>
  <order id=\"8\">
    <customer>bob</customer>
    <item sku=\"c3\">5</item>
  </order>
</orders>
";

#[test]
fn xml_is_read_with_attributes_text_and_repeated_elements() {
    let run = hawk(&["-i", "xml", "-o", "json", "."], ORDERS_XML);
    assert_eq!(
        run.stdout,
        "{\"orders\":{\"@region\":\"eu\",\"order\":[{\"@id\":7,\"customer\":\"ann & co\",\
         \"item\":[{\"@sku\":\"a1\",\"#text\":2},{\"@sku\":\"b2\",\"#text\":1}],\"note\":\"a < b\",\"empty\":null},\
         {\"@id\":8,\"customer\":\"bob\",\"item\":{\"@sku\":\"c3\",\"#text\":5}}]}}\n",
        "{}",
        run.stderr
    );
    let program = "source('-', { format = 'xml', rows = 'orders.order' }):select({ id = '@id', 'customer' })";
    let run = hawk(&["-o", "csv", program], ORDERS_XML);
    assert_eq!(run.stdout, "id,customer\n7,ann & co\n8,bob\n", "{}", run.stderr);
    let error = failure(&["-i", "xml", "."], "<a><b></a>");
    assert!(error.contains("cannot read"), "{error}");
}

#[test]
fn xml_is_written_as_it_is_read() {
    // A document read and written is the same but for the declaration and comments.
    let run = hawk(&["-i", "xml", "-o", "xml", "."], ORDERS_XML);
    let expected = ORDERS_XML
        .replace("<?xml version=\"1.0\"?>\n<!-- orders -->\n", "")
        .replace("<![CDATA[a < b]]>", "a &lt; b");
    assert_eq!(run.stdout, expected, "{}", run.stderr);
    // Rows that are not one document are held in `rows`.
    let run = hawk(&["-i", "csv", "-o", "xml", "."], "a,b\n1,x\n2,\n");
    assert_eq!(
        run.stdout,
        "<rows>\n  <row>\n    <a>1</a>\n    <b>x</b>\n  </row>\n  <row>\n    <a>2</a>\n    <b/>\n  </row>\n</rows>\n",
        "{}",
        run.stderr
    );
    let error = failure(&["-i", "csv", "-o", "xml", "."], "a,b c\n1,x\n");
    assert!(error.contains("cannot be the name of an XML element"), "{error}");
}

/// Aggregates of plain columns with no key are taken from the columns of a Parquet
/// file without rows being built, and must give what the rows give.
#[test]
fn aggregates_over_parquet_columns_match_those_over_rows() {
    let dir = dir("parquet_columns");
    let out = dir.join("t.parquet").to_str().unwrap().to_string();
    let csv = "i,f,d,s,big\n1,1.5e0,1.50,b,9223372036854775807\n,2.5e0,,a,1\n3,,0.25,,\n-4,-1e0,2,c,-1\n";
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], csv);
    assert_eq!(run.stderr, "");
    let program = "{ n = count(), ci = count('i'), si = sum('i'), ai = avg('i'), lo = min('i'), hi = max('i'), \
                   sf = sum('f'), af = avg('f'), mf = min('f'), sd = sum('d'), cs = count('s'), \
                   ms = min('s'), fs = first('s'), u = count_distinct('i') }";
    let columns = hawk(&["-o", "json", program, &out], "");
    let rows = hawk(&["-i", "csv", "-o", "json", program], csv);
    assert_eq!(columns.stdout, rows.stdout, "{}{}", columns.stderr, rows.stderr);
    // A sum of whole numbers is exact past 64 bits, so one that passes the largest
    // integer and comes back is that integer, from columns and from rows.
    let sum = hawk(&["-o", "csv", "{ sb = sum('big') }", &out], "");
    let rows = hawk(&["-i", "csv", "-o", "csv", "{ sb = sum('big') }"], csv);
    assert_eq!(sum.stdout, "sb\n9223372036854775807\n", "{}", sum.stderr);
    assert_eq!(sum.stdout, rows.stdout);
    let past = hawk(
        &["-i", "csv", "-o", "csv", "{ s = sum('v') }"],
        "v\n9223372036854775807\n9223372036854775807\n3\n",
    );
    assert_eq!(past.stdout, "s\n18446744073709551617\n", "{}", past.stderr);
    // A key column, or an aggregate of an expression, is worked out from rows.
    let keyed = hawk(
        &["-o", "csv", "{ 's', t = sum('i'), e = sum(|(i or 0) * 2|) }", &out],
        "",
    );
    assert_eq!(keyed.stdout, "s,t,e\nb,1,2\na,0,0\n,3,6\nc,-4,-8\n", "{}", keyed.stderr);
}

/// Lua compiles `x - 0` as `x + 0`, so taking the constant 0 from the float -0.0 gives
/// 0.0, natively as in Lua. `a % 0.5` is -0.0 for the least integer.
#[test]
fn taking_the_constant_0_from_minus_0_gives_0_as_lua_does() {
    let csv = "a\n-9223372036854775808\n";
    for program in [
        "{ x = |(a % 0.5) - 0|, y = |(a % 0.5) - (1 - 1)| }",
        "local id = function(v) return v end; return select { x = |id((a % 0.5) - 0)|, y = |id((a % 0.5) - (1 - 1))| }",
    ] {
        let run = hawk(&["-i", "csv", "-o", "json", program], csv);
        assert_eq!(run.stdout, "{\"x\":0.0,\"y\":0.0}\n", "{program}: {}", run.stderr);
    }
}

/// A decimal of up to 16 digits is a number in hawk's Lua, and a longer one is a
/// userdata. A program must not be able to tell them apart but by `type()`.
#[test]
fn a_decimal_is_exact_whichever_way_lua_holds_it() {
    let csv = "v,w\n7.25,2.50\n";
    let program = "{ a = |v + w|, one = |w * 1|, m = |v * w|, neg = |-w|, d = |v / w|, f = |w * 1.5|, \
        over = |decimal('30000000000000000.5') * v|, edge = |decimal('36028797018963967') + 1|, \
        tiny = |decimal('0.000000000000000001') * decimal('0.1')|, mt = |math.type(v)|, k = |v.kind|, \
        s = |v .. '!'|, cmp = |v > w and v >= 7.25 and w < 3 and w == 2.5 and w ~= v|, \
        key = |r => ({ [r.w] = 'hit' })[decimal('2.5')]|, tab = |{ x = v, list = { w, w * 2 } }|, \
        abs = |math.abs(-v)|, mx = |math.max(v, w, 3)|, num = |tonumber(w)|, i = |int128(5) * w|, \
        mon = |money(v, 'EUR') * w|, fmt = |string.format('%.1f %d', v, decimal('3.00'))| }";
    let run = hawk(&["-i", "csv", "-o", "json", program], csv);
    assert_eq!(
        run.stdout,
        "{\"a\":9.75,\"one\":2.50,\"m\":18.1250,\"neg\":-2.50,\"d\":2.9,\"f\":3.750,\
         \"over\":217500000000000003.625,\"edge\":36028797018963968,\"tiny\":0.0000000000000000001,\
         \"mt\":\"decimal\",\"k\":\"decimal\",\"s\":\"7.25!\",\"cmp\":true,\"key\":\"hit\",\
         \"tab\":{\"x\":7.25,\"list\":[2.50,5.00]},\"abs\":7.25,\"mx\":7.25,\"num\":2.5,\"i\":12.50,\
         \"mon\":\"18.1250 EUR\",\"fmt\":\"7.2 3\"}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-i", "csv", "-o", "csv", "update(function(r) r.w = r.w + r.v end)"],
        csv,
    );
    assert_eq!(run.stdout, "v,w\n7.25,9.75\n", "{}", run.stderr);
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "sort { |-v * w| }:select { t = sum(|v * w|), n = sum('w') }",
        ],
        "v,w\n7.25,2.50\n1,0.5\n",
    );
    assert_eq!(run.stdout, "t,n\n18.6250,3.00\n", "{}", run.stderr);
    let error = failure(&["-i", "csv", "{ x = |v < 'a'| }"], csv);
    assert!(
        error.contains("cannot order \"7.25\" (decimal) and \"a\" (string)"),
        "{error}"
    );
    let error = failure(&["-i", "csv", "{ x = |v + missing| }"], csv);
    assert!(error.contains("cannot work out 7.25 (decimal) +"), "{error}");
    // A plain number has no part in this: its errors are Lua's.
    let error = failure(&["-i", "csv", "{ x = |qty + missing| }"], "qty\n1\n");
    assert!(
        error.contains("attempt to perform arithmetic on a nil value"),
        "{error}"
    );
}

/// An expression that hawk works out from the columns of a Parquet file must give what
/// Lua gives for each row, which is what the same rows as CSV get.
#[test]
fn native_expressions_match_lua() {
    let dir = dir("native");
    let out = dir.join("t.parquet").to_str().unwrap().to_string();
    let csv = "i,f,d,s,n\n\
               1,1.5e0,1.50,b,1\n\
               -4,-2.5e-1,0.25,a,\n\
               3,3e0,2.00,c,3\n\
               9007199254740993,9.007199254740992e15,12345678901.25,b,4\n\
               0,0e0,-0.05,,5\n";
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], csv);
    assert_eq!(run.stderr, "");
    let both = |program: &str| {
        let columns = hawk(&["-o", "json", program, &out], "");
        let rows = hawk(&["-i", "csv", "-o", "json", program], csv);
        assert_eq!(
            columns.stdout, rows.stdout,
            "{program}\n{}{}",
            columns.stderr, rows.stderr
        );
        assert_eq!(
            columns.stderr,
            rows.stderr.replace("-:", &format!("{out}:")),
            "{program}"
        );
        columns.stdout
    };
    let numbers = [
        "i + 1",
        "i * i",
        "i - f",
        "i / 2",
        "i / 0",
        "f * 2.5",
        "f / i",
        "-i",
        "-f",
        "-d",
        "d * i",
        "d + d",
        "d - 1",
        "d * 1.5",
        "d * (1 - 0.25)",
        "d * d",
        "i * 9223372036854775807",
        "d * 100000000000000",
        "d + i - 2 * d",
        "1.5 * d - 0.5",
        "(i + 2) * (i - 2)",
        "i + n",
        "d / 2",
        "f + d",
        "i // 2",
        "i % 3",
        "d ^ 2",
        "#s",
    ];
    let tests = [
        "i > 2",
        "i == 3",
        "i ~= 3",
        "i <= -4",
        "f < i",
        "i < f",
        "f >= 1.5",
        "i == f",
        "i ~= f",
        "d > 1.5",
        "d == 1.5",
        "d ~= 2",
        "d <= i",
        "i < d",
        "d == f",
        "s == 'b'",
        "s ~= \"b\"",
        "s < 'c'",
        "s >= 'b'",
        "i == 'x'",
        "s == 3",
        "s ~= d",
        "i > 1 and d < 5",
        "not (i > 1) or s == 'a'",
        "i > 0 == (d > 1)",
        "not (i > 1 and f > 1) and not (s == 'c')",
        "i > 1 and s",
        "n == 3",
        "n",
        "i",
        "s",
        "d * i > 3.5",
        "i * 2 > f + 1",
        "-d < 0",
        "i > 2 or i < 0",
    ];
    // A function that is not a lambda is always run by Lua, so it gives what the
    // expression gives in Lua for each row of the CSV.
    let column = regex::Regex::new(r"\b([ifdsn])\b").unwrap();
    let lua = |native: &str, function: &str| {
        let (by_native, by_lua) = (
            hawk(&["-i", "csv", "-o", "json", native], csv),
            hawk(&["-i", "csv", "-o", "json", function], csv),
        );
        assert_eq!(
            by_native.stdout, by_lua.stdout,
            "{function}\n{}{}",
            by_native.stderr, by_lua.stderr
        );
        assert_eq!(by_native.stderr.is_empty(), by_lua.stderr.is_empty(), "{function}");
    };
    for expression in numbers.iter().chain(&tests) {
        let function = format!("function(r) return {} end", column.replace_all(expression, "r.$1"));
        lua(
            &format!("select {{ x = |{expression}| }}"),
            &format!("select {{ x = {function} }}"),
        );
        lua(
            &format!("where(|{expression}|):select {{ 's', n = count(), t = sum('d') }}"),
            &format!("where({function}):select {{ 's', n = count(), t = sum('d') }}"),
        );
        lua(
            &format!("select {{ 's', t = sum(|{expression}|), n = count(|{expression}|) }}"),
            &format!("select {{ 's', t = sum({function}), n = count({function}) }}"),
        );
        both(&format!("select {{ x = |{expression}| }}"));
        both(&format!(
            "select {{ x = |r => {}| }}",
            expression.replace("i", "r.i").replace("f", "r.f")
        ));
        both(&format!("select {{ x = \"{}\" }}", expression.replace('"', "'")));
        both(&format!(
            "where(|{expression}|):select {{ n = count(), t = sum('i'), m = max('d') }}"
        ));
        both(&format!(
            "where(|{expression}|):select {{ 's', n = count(), t = sum('d') }}"
        ));
        both(&format!("where(|{expression}|)"));
    }
    for expression in numbers {
        both(&format!(
            "select {{ t = sum(|{expression}|), m = max(|{expression}|), n = count(|{expression}|) }}"
        ));
        both(&format!(
            "select {{ 's', t = sum(|{expression}|), a = avg(|{expression}|) }}"
        ));
    }
    both("select { 's', 'i', n = count(), t = sum('f'), u = sum('d'), c = count('n'), v = sum('n'), l = min('s') }");
    both("select { 'n', n = count(), t = sum('i') }");
    both("select { 'd', n = count() }");
    both("where(|i > -10|):where(|d < 100|):head(2)");
    // A local of the program is not a column, whatever it is called.
    let shadowed = both("local i = 100\nreturn where(|i > 50|):select { n = count() }");
    assert_eq!(shadowed, "{\"n\":5}\n");
    assert_eq!(both("where(|i > 2|):select { n = count() }"), "{\"n\":2}\n");
    // Operators, literals and calls of Lua's library, some of which give up on a
    // decimal, a nil or a division by 0.
    let more = [
        "i // 2",
        "i // 0",
        "-i // 3",
        "i % 3",
        "i % -3",
        "-i % 3",
        "i % 0",
        "f % 2",
        "f // 0.5",
        "f % -1.5",
        "f ^ 2",
        "i ^ 0.5",
        "2 ^ i",
        "-i ^ 2",
        "d % 2",
        "d // 1",
        "d ^ 2",
        "#s",
        "s .. 'x'",
        "s .. i",
        "i .. s",
        "f .. s",
        "d .. s",
        "i .. 1",
        "math.abs(i)",
        "math.abs(f)",
        "math.abs(d)",
        "math.floor(f)",
        "math.ceil(f)",
        "math.floor(i / 2)",
        "math.ceil(i)",
        "math.floor(d)",
        "math.sqrt(i)",
        "math.max(i, 2)",
        "math.min(i, 2, 3)",
        "math.max(f, 1.0)",
        "math.min(f, i)",
        "math.max(s, 'b')",
        "math.max(n, 2)",
        "s:upper()",
        "string.lower(s)",
        "s:len()",
        "string.len(s)",
        "s:sub(1, 1)",
        "s:sub(-1)",
        "s:sub(2)",
        "s:upper():sub(1, 1) .. '!'",
        "i > 1 and 'big' or 'small'",
        "i > 1 and n or f",
        "n or 0",
        "s or 'none'",
        "n and n * 2",
        "s and #s > 0",
        "not s",
        "not n",
        "true",
        "false",
        "nil",
        "i == nil",
        "n == nil",
        "n ~= nil",
        "s == true",
        "(i > 1) == true",
        "f / i % 2",
        "math.abs(i) % 3 == 1 and math.floor(f) >= 1",
    ];
    let field = regex::Regex::new(r"\b([ifdsn])\b").unwrap();
    for expression in more {
        let function = format!("function(r) return {} end", column.replace_all(expression, "r.$1"));
        lua(
            &format!("select {{ x = |{expression}| }}"),
            &format!("select {{ x = {function} }}"),
        );
        lua(
            &format!("where(|{expression}|):select {{ 's', n = count() }}"),
            &format!("where({function}):select {{ 's', n = count() }}"),
        );
        both(&format!("select {{ x = |{expression}| }}"));
        both(&format!(
            "select {{ x = |r => {}| }}",
            field.replace_all(expression, "r.$1")
        ));
        both(&format!("where(|{expression}|):select {{ 's', n = count() }}"));
    }
    // A function the program replaced, or a column with the name of its library, is
    // left to Lua.
    let replaced = both("math.abs = function(x) return 7 end\nreturn select { x = |math.abs(i)| }");
    assert_eq!(replaced.matches("7").count(), 5, "{replaced}");
}

/// A Parquet file of several row groups gives the same results whatever number of
/// threads decode it, and the rows keep their order and their numbers.
#[test]
fn threads_change_nothing_but_speed() {
    let dir = dir("threads");
    let out = dir.join("t.parquet").to_str().unwrap().to_string();
    let mut csv = String::from("id,k,price,name\n");
    for id in 0..300_000i64 {
        let price = if id % 1000 == 7 {
            String::new()
        } else {
            format!("{}.{:02}", id % 997, id % 100)
        };
        csv.push_str(&format!("{id},{},{price},n{}\n", id % 13, id % 31));
    }
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], &csv);
    assert_eq!(run.stderr, "");
    let programs = [
        "select { n = count(), t = sum(|id * 2|), p = sum('price'), m = max('price') }",
        "select { 'k', 'name', n = count(), t = sum('id'), p = max('price'), q = sum(|k * id|) }",
        "where(|id % 2 == 0 and k > 3|):select { 'k', n = count() }",
        "where(|k == 5 and id > 1000|):select { 'id', r = |at.row| }:head(3)",
        "select { 'id' }:head(2)",
        "where(|id > 299990|):select { 'id', r = |at.row| }",
    ];
    for program in programs {
        let one = hawk(&["-j", "1", "-o", "json", program, &out], "");
        assert_eq!(one.stderr, "", "{program}");
        for threads in ["2", "5"] {
            let many = hawk(&["-j", threads, "-o", "json", program, &out], "");
            assert_eq!(
                (many.stdout, many.stderr),
                (one.stdout.clone(), String::new()),
                "{program} -j {threads}"
            );
        }
        let set = hawk(&["-o", "json", &format!("threads(3):{program}"), &out], "");
        assert_eq!(set.stdout, one.stdout, "threads(3):{program}");
    }
    let zero = hawk(&["-o", "json", "threads(0):select { n = count() }", &out], "");
    assert!(
        zero.stderr.contains("threads: expected a count of at least 1, got 0"),
        "{}",
        zero.stderr
    );
    let zero = hawk(&["-j", "0", "-o", "json", "select { n = count() }", &out], "");
    assert!(!zero.stderr.is_empty());
}

/// Row groups that a `where` passes over between two that it reads do not stop the
/// threads that decode ahead, however many there are.
#[test]
fn threads_decode_past_a_run_of_skipped_row_groups() {
    let dir = dir("threads_skipped");
    let out = dir.join("t.parquet").to_str().unwrap().to_string();
    let mut csv = String::from("id\n");
    for id in 0..7 * 65_536i64 {
        csv.push_str(&format!("{id}\n"));
    }
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], &csv);
    assert_eq!(run.stderr, "");
    let program = "where(|id < 2 or id > 458750|):select { 'id', r = |at.row| }";
    let mut child = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(["-j", "2", "-o", "csv", program, &out])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            panic!("hawk did not finish");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "id,r\n0,1\n1,2\n458751,458752\n"
    );
}

/// A `where` passes over a row group of a Parquet file whose statistics show that no
/// row passes, and gives what the same rows as CSV give, row numbers and errors too.
#[test]
fn row_groups_are_passed_over_only_when_no_row_can_pass() {
    let dir = dir("skips");
    let out = dir.join("t.parquet").to_str().unwrap().to_string();
    let mut csv = String::from("id,d,f,s,n\n");
    for id in 0..200_000i64 {
        // Each row group of 65,536 rows has its own range of every column.
        let group = id / 65_536;
        let d = format!("{}.{:02}", group * 100 - 150 + id % 50, id % 100);
        let n = if group == 2 && id % 5000 == 0 {
            String::new()
        } else {
            (group * 10).to_string()
        };
        csv.push_str(&format!("{id},{d},{}e0,t{group}x{},{n}\n", group as f64 * 1.5, id % 7));
    }
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], &csv);
    assert_eq!(run.stderr, "");
    let tests = [
        "id > 150000",
        "id < 10",
        "id >= 65536 and id < 65540",
        "id * 2 > 399990",
        "-id > -3",
        "d < -149",
        "d > 249.5",
        "d == -100.25",
        "d * 2 < -298",
        "d - 100 > 149.9",
        "d > 50 and d < 51",
        "f > 3",
        "f == 1.5",
        "f < 0",
        "f ~= 0",
        "not (f >= 0)",
        "s == 't1x3'",
        "s < 't1'",
        "s > 't2x6'",
        "s >= 't3'",
        "s == 3",
        "s ~= 3",
        "n > 15",
        "n == 0",
        "n < 5 or id > 199990",
        "id / 1000 > 199.99",
        "id > 1e9",
        "1 > 2",
        "id ~= id",
    ];
    for test in tests {
        let program = format!("where(|{test}|):select {{ 'id', r = |at.row| }}:head(4)");
        let columns = hawk(&["-o", "json", &program, &out], "");
        let rows = hawk(&["-i", "csv", "-o", "json", &program], &csv);
        assert_eq!(columns.stdout, rows.stdout, "{test}\n{}{}", columns.stderr, rows.stderr);
        assert_eq!(columns.stderr.is_empty(), rows.stderr.is_empty(), "{test}");
        let program = format!("where(|{test}|):select {{ c = count(), t = sum('id') }}");
        let columns = hawk(&["-o", "json", &program, &out], "");
        let rows = hawk(&["-i", "csv", "-o", "json", &program], &csv);
        assert_eq!(columns.stdout, rows.stdout, "{test}\n{}{}", columns.stderr, rows.stderr);
    }
}

/// A null is worked out as hawk's Lua works out nil, and a row where that fails is
/// left to Lua alone. Results, failures and the rows written before a failure are
/// those of the row path and of Lua functions.
#[test]
fn nulls_are_worked_out_as_lua_does() {
    let dir = dir("nulls");
    let out = dir.join("t.parquet").to_str().unwrap().to_string();
    let mut csv = String::from("id,n,d,s\n");
    for id in 0..140_000i64 {
        let n = if id % 9_000 == 4 {
            String::new()
        } else {
            (id % 11).to_string()
        };
        let d = if id % 70_001 == 5 {
            String::new()
        } else {
            format!("{}.{:02}", id % 97, id % 100)
        };
        let s = if id % 50_000 == 7 {
            String::new()
        } else {
            format!("k{}", id % 5)
        };
        csv.push_str(&format!("{id},{n},{d},{s}\n"));
    }
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], &csv);
    assert_eq!(run.stderr, "");
    let column = regex::Regex::new(r"\b(id|n|d|s)\b").unwrap();
    let lambda = regex::Regex::new(r"\|([^|]*)\|").unwrap();
    let programs = [
        "where(|n == 3|):select { c = count(), t = sum('id') }",
        "where(|n ~= 3 and s == 'k2'|):select { 's', c = count() }",
        "where(|n > 9|):select { c = count() }",
        "where(|n > 9|):select { 'id' }:head(3)",
        "where(|id > 9000 and n > 9|):select { 'id' }:head(3)",
        "where(|d * 2 > 190|):select { 'id', x = |d * n| }:head(5)",
        "select { 's', t = sum(|id * 2|), c = count(|n == 1|), m = max(|d + 1|) }",
        "select { t = sum(|n * 2|) }",
        "select { 's', c = count(|s == 'k1'|) }",
        "where(|s < 'k3'|):select { 's', c = count(), t = sum(|d|) }",
        "where(|n == n and not (n >= 3)|):select { c = count(), t = sum('id') }",
        "where(|n ~= 3 or s == 'k1'|):select { 's', c = count() }",
        "where(|not (d > 50) and s < 'k2'|):select { c = count(), t = max('d') }",
        "select { 's', a = count(|n > 3 and d > 10|), b = count(|n > 3 or s == 'k1'|), c = sum(|d * 2|) }",
        "select { x = |n > 3 and d > 10|, y = |n == nil|, z = |not (s ~= 'k1')| }:head(12)",
        "where(|id > 8990 and id < 9010|):select { 'id', x = |n > 3 or n == 0|, y = |d < 5 and n ~= 1| }",
        "where(|n + 1 > 10|):select { 'id' }:head(3)",
        "where(|id > 8900 and n + 1 > 10|):select { 'id' }:head(2)",
        "where(|id > 8900 and n + 1 > 10|):select { 'id' }:head(20)",
    ];
    for program in programs {
        let columns = hawk(&["-o", "json", program, &out], "");
        let rows = hawk(&["-i", "csv", "-o", "json", program], &csv);
        assert_eq!(
            columns.stdout, rows.stdout,
            "{program}\n{}{}",
            columns.stderr, rows.stderr
        );
        assert_eq!(columns.stderr, rows.stderr, "{program}");
        let functions = lambda.replace_all(program, |found: &regex::Captures| {
            format!("function(r) return {} end", column.replace_all(&found[1], "r.$1"))
        });
        let lua = hawk(&["-i", "csv", "-o", "json", &functions], &csv);
        assert_eq!(rows.stdout, lua.stdout, "{functions}\n{}", lua.stderr);
        assert_eq!(rows.stderr.is_empty(), lua.stderr.is_empty(), "{functions}");
    }
}

/// Row groups tallied on other threads merge to what one thread and the CSV row path
/// give, with groups in the order first seen and sums that pass 64 bits.
#[test]
fn tallies_merge_as_one_thread_works() {
    let dir = dir("tallies");
    let out = dir.join("t.parquet").to_str().unwrap().to_string();
    let mut csv = String::from("id,k,big,price,name,maybe\n");
    for id in 0..270_000i64 {
        // Later row groups bring new keys, and `big` passes 64 bits within a group.
        let k = if id < 65_536 { id % 3 } else { id % 7 + id / 65_536 * 10 };
        let big = 4_000_000_000_000_000_000i64 - id;
        let maybe = if id % 977 == 0 {
            String::new()
        } else {
            format!("{}.5", id % 41)
        };
        csv.push_str(&format!(
            "{id},{k},{big},{}.{:02},n{},{maybe}\n",
            id % 500,
            id % 100,
            id % 13
        ));
    }
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], &csv);
    assert_eq!(run.stderr, "");
    let programs = [
        "select { 'k', n = count(), t = sum('id'), p = sum('price'), a = min('price'), b = max(|price * k|) }",
        "select { 'k', s = sum('big') }",
        "select { s = sum('big'), n = count('name'), m = min('id') }",
        "where(|id % 5 == 0 or k > 30|):select { 'name', 'k', n = count(), t = sum(|id - k|) }",
        "where(|price > 250|):where(|k ~= 1|):select { 'k', n = count(), t = max('big') }",
        "select { 'name', c = count(|price > 100|) }",
        "where(|id < 0|):select { n = count(), t = sum('id') }",
        "select { 'k', c = count('maybe'), t = sum('maybe'), a = min('maybe'), b = max('maybe') }",
        "select { 'k', a = avg('id'), b = avg('price'), c = avg('maybe'), d = avg(|price * k|) }",
        "where(|k > 20|):select { 'name', a = avg(|id - k|) }",
        "select { 'k', a = avg('big') }",
        "select { a = avg('big'), b = avg('id') }",
        "where(|maybe ~= nil|):where(|maybe * 2 > 40|):select { n = count(), t = sum('id'), a = min('maybe'), b = max('maybe'), c = avg('big') }",
        "where(|price > 250 and k < 5|):select { n = count('maybe'), t = sum('maybe'), m = min('big'), x = max('price'), a = avg('maybe') }",
        "where(|k > 1000|):select { n = count(), t = sum('maybe'), m = min('id'), a = avg('id') }",
        "where(|k ~= 1|):where(|price * price * price * price > 100|):select { n = count(), t = sum('id') }",
    ];
    for program in programs {
        let one = hawk(&["-j", "1", "-o", "json", program, &out], "");
        let many = hawk(&["-j", "4", "-o", "json", program, &out], "");
        let rows = hawk(&["-i", "csv", "-o", "json", program], &csv);
        assert_eq!(one.stderr, "", "{program}");
        assert_eq!(many.stdout, one.stdout, "{program}\n{}", many.stderr);
        assert_eq!(rows.stdout, one.stdout, "{program}\n{}", rows.stderr);
    }
}

/// Text columns that Parquet codes through a dictionary, and those it does not, give
/// what the CSV row path gives, in filters, comparisons and groups.
#[test]
fn coded_text_matches_rows() {
    let dir = dir("coded");
    let out = dir.join("t.parquet").to_str().unwrap().to_string();
    let mut csv = String::from("id,few,many\n");
    for id in 0..150_000i64 {
        let few = match id % 9 {
            0 => String::new(),
            1 => "\"\"".to_string(),
            n => format!("w{n}"),
        };
        // The second row group has a different word in every row.
        let many = if id < 65_536 {
            format!("m{}", id % 4)
        } else {
            format!("u{id}")
        };
        csv.push_str(&format!("{id},{few},{many}\n"));
    }
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], &csv);
    assert_eq!(run.stderr, "");
    let programs = [
        "where(|few == 'w3'|):select { c = count(), t = sum('id') }",
        "where(|few ~= 'w3' and few < 'w6'|):select { 'few', c = count() }",
        "where(|'w4' <= few|):select { c = count() }",
        "where(|many == 'm2' or many == 'u70000'|):select { 'many', c = count() }",
        "where(|many > 'u149990'|):select { c = count(), t = max('id') }",
        "where(|many > 'u149990'|):select { 'id', 'many' }:head(3)",
        "select { 'few', c = count(), t = sum('id') }",
        "select { 'many', c = count() }:head(5)",
        "where(|few == many|):select { c = count() }",
    ];
    for program in programs {
        for threads in ["1", "3"] {
            let columns = hawk(&["-j", threads, "-o", "json", program, &out], "");
            let rows = hawk(&["-i", "csv", "-o", "json", program], &csv);
            assert_eq!(
                columns.stdout, rows.stdout,
                "{program} -j {threads}\n{}{}",
                columns.stderr, rows.stderr
            );
            assert_eq!(columns.stderr, rows.stderr, "{program}");
        }
    }
}

/// Rows that are objects are the same row only when they have the same names with the
/// same values, in any order.
#[test]
fn set_operations_compare_objects_by_name_and_value() {
    let dir = dir("set_names");
    let right = file(&dir, "r.json", "{\"b\":1}\n{\"y\":2,\"x\":1}\n");
    let left = "{\"a\":1}\n{\"x\":1,\"y\":2}\n";
    let union = hawk(&["-o", "json", &format!("input:union(source('{right}'))")], left);
    assert_eq!(
        union.stdout, "{\"a\":1}\n{\"x\":1,\"y\":2}\n{\"b\":1}\n",
        "{}",
        union.stderr
    );
    let except = hawk(&["-o", "json", &format!("input:except(source('{right}'))")], left);
    assert_eq!(except.stdout, "{\"a\":1}\n", "{}", except.stderr);
    let intersect = hawk(&["-o", "json", &format!("input:intersect(source('{right}'))")], left);
    assert_eq!(intersect.stdout, "{\"x\":1,\"y\":2}\n", "{}", intersect.stderr);
}

#[test]
fn a_join_condition_tests_each_pair() {
    let dir = dir("join_condition");
    let customers = file(
        &dir,
        "c.csv",
        "id,name,since\n10,ann,2024-02-01\n11,bob,2024-02-01\n12,cyd,2023-01-01\n",
    );
    let orders = "id,customer_id,at\n1,10,2024-03-01\n2,11,2024-01-05\n3,12,2024-02-01\n";
    let join = |call: &str| {
        let program = format!("input:{call}");
        hawk(&["-i", "csv", "-o", "csv", &program.replace("{c}", &customers)], orders)
    };
    let condition = "|o, c => o.customer_id == c.id and o.at >= c.since|";
    let run = join(&format!("join(source('{{c}}'), {condition})"));
    assert_eq!(
        run.stdout, "id,customer_id,at,name,since\n1,10,2024-03-01,ann,2024-02-01\n3,12,2024-02-01,cyd,2023-01-01\n",
        "{}",
        run.stderr
    );
    let run = join(&format!(
        "left_join(source('{{c}}'), {condition}):select {{ 'id', 'name' }}"
    ));
    assert_eq!(run.stdout, "id,name\n1,ann\n2,\n3,cyd\n", "{}", run.stderr);
    let run = join(&format!("anti_join(source('{{c}}'), {condition})"));
    assert_eq!(run.stdout, "id,customer_id,at\n2,11,2024-01-05\n", "{}", run.stderr);
    let run = join("semi_join(source('{c}'), |o, c => o.at < c.since|)");
    assert_eq!(run.stdout, "id,customer_id,at\n2,11,2024-01-05\n", "{}", run.stderr);
    let run = join("join(source('{c}'), |customer_id > 1|)");
    assert!(
        run.stderr.contains("join: a condition takes the two rows"),
        "{}",
        run.stderr
    );
}

#[test]
fn join_renames_or_drops_columns_of_the_right() {
    let dir = dir("join_renames");
    let right = file(&dir, "r.csv", "id,x,y\n1,z,9\n");
    let left = "id,x\n1,a\n2,b\n";
    let join = |renames: &str| {
        let program = format!("input:left_join(source('{right}'), 'id', {renames})");
        hawk(&["-i", "csv", "-o", "csv", &program], left)
    };
    let run = join("{ x = 'rx', y = false }");
    assert_eq!(run.stdout, "id,x,rx\n1,a,z\n2,b,\n", "{}", run.stderr);
    for (renames, error) in [
        (
            "{}",
            "left_join: both sides have x; rename the right one, as left_join(other, keys, { x = \"x_2\" })",
        ),
        (
            "{ x = 'rx', w = 'v' }",
            "left_join: the right side has no column w to rename",
        ),
        ("{ x = false, id = 'key' }", "left_join: id is a key of both sides"),
        (
            "{ x = 1 }",
            "left_join: a rename is old = \"new\", or old = false to drop it",
        ),
    ] {
        let run = join(renames);
        assert!(run.stderr.contains(error), "{renames}: {}", run.stderr);
    }
}

/// A range frame finds the rows within its distance among those with an order value,
/// wherever the rows without one are put.
#[test]
fn a_range_frame_holds_whether_nulls_come_first_or_last() {
    let input = "t,v\n,1\n1,2\n2,3\n3,4\n";
    for order in ["'t'", "nulls_first 't'", "desc 't'", "nulls_first(desc 't')"] {
        let program =
            format!("update {{ s = sum('v'):window {{ order = {{ {order} }}, unit = 'range', preceding = 1 }} }}");
        let run = hawk(&["-i", "csv", "-o", "csv", &program], input);
        let expected = match order.contains("desc") {
            false => "t,v,s\n,1,1\n1,2,2\n2,3,5\n3,4,7\n",
            true => "t,v,s\n,1,1\n1,2,5\n2,3,7\n3,4,4\n",
        };
        assert_eq!(run.stdout, expected, "{order}\n{}", run.stderr);
    }
}

#[test]
fn a_snapshot_holds_every_row_whatever_its_first_use_reads() {
    let run = repl(
        "repl_snapshot_head",
        "s = input:snapshot()\n.format csv\ns:head(1) { 'id' }\ns { n = count() }\n",
    );
    assert_eq!(run.stdout, "id\n1\nn\n4\n", "{}", run.stderr);
}

/// The state that `begin` returns reaches every function of a later column: those of
/// an aggregate, of its `where()`, and of the `by` and `order` of its window.
#[test]
fn begin_state_reaches_functions_inside_aggregates() {
    let begin = "begin(function() return 3 end)";
    let output = orders(&format!(
        "{begin}:select {{ n = count():where(function(r, s) return r.qty >= s end), t = sum(function(r, s) return s end) }}"
    ));
    assert_eq!(output, "n,t\n1,12\n");
    let output = orders(&format!(
        "{begin}:update {{ p = row_number():window {{ order = {{ function(r, s) return r.id % s end }} }} }} {{ 'id', 'p' }}"
    ));
    assert_eq!(output, "id,p\n1,2\n2,4\n3,1\n4,3\n");
}

#[test]
fn booleans_are_ordered_false_first() {
    let input = "{\"b\":true}\n{\"b\":false}\n{\"b\":null}\n";
    let run = hawk(&["-o", "json", "sort { 'b' }"], input);
    assert_eq!(
        run.stdout, "{\"b\":false}\n{\"b\":true}\n{\"b\":null}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-o", "json", "select { lo = min('b'), hi = max('b') }"], input);
    assert_eq!(run.stdout, "{\"lo\":false,\"hi\":true}\n", "{}", run.stderr);
}

#[test]
fn an_array_with_too_many_empty_places_fails() {
    let error = failure(
        &[
            "-o",
            "json",
            "update(function(r) local a = array(); a[1e9] = 1; r.a = a end)",
        ],
        "{}",
    );
    assert!(
        error.contains("an array has an item at 1000000000 but only 1 items"),
        "{error}"
    );
}

/// Files of formats that are written whole stay open until the end, however many
/// there are, so that each holds every row it was given.
#[test]
fn split_outputs_keep_every_row_past_the_open_file_limit() {
    let dir = dir("split_many");
    let mut csv = String::from("k,v\n");
    for row in 0..600 {
        csv.push_str(&format!("{},{row}\n", row % 300));
    }
    let out = dir.to_str().unwrap();
    for extension in ["parquet", "csv"] {
        let run = hawk(&["-i", "csv", &format!("write('{out}/{{k}}.{extension}')")], &csv);
        assert_eq!(run.stderr, "", "{extension}");
        let file = format!("{out}/299.{extension}");
        let back = hawk(&["-o", "csv", ".", &file], "");
        assert_eq!(back.stdout, "k,v\n299,299\n299,599\n", "{extension}\n{}", back.stderr);
    }
}

/// The text `false` of a CSV field is false to `all` and `any`, and a JSON string
/// `"false"` is text, which is true.
#[test]
fn all_and_any_read_the_text_false_as_false() {
    let run = hawk(
        &["-i", "csv", "-o", "csv", "select { a = all('f'), b = any('f') }"],
        "f\ntrue\nfalse\n",
    );
    assert_eq!(run.stdout, "a,b\nfalse,true\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "-o", "csv", "select { b = any('f') }"], "f\nfalse\n\n");
    assert_eq!(run.stdout, "b\nfalse\n", "{}", run.stderr);
    let run = hawk(&["-o", "json", "select { a = all('f') }"], "{\"f\":\"false\"}\n");
    assert_eq!(run.stdout, "{\"a\":true}\n", "{}", run.stderr);
}

/// Rows held by a sort, a join and a snapshot keep every kind of value, the names of
/// rows that name their own fields, and the spacing of text rows.
#[test]
fn held_rows_keep_their_values_names_and_lines() {
    let json = "{\"id\":2,\"tags\":[\"a\",null],\"at\":{\"x\":1.5}}\n{\"id\":1,\"other\":true}\n";
    let run = hawk(&["-o", "json", "sort { 'id' }"], json);
    assert_eq!(
        run.stdout, "{\"id\":1,\"other\":true}\n{\"id\":2,\"tags\":[\"a\",null],\"at\":{\"x\":1.5}}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &[
            "-o",
            "json",
            "update { d = |date('2024-03-01')| }:sort { desc 'id' } { 'id', 'd' }",
        ],
        json,
    );
    assert_eq!(
        run.stdout, "{\"id\":2,\"d\":\"2024-03-01\"}\n{\"id\":1,\"d\":\"2024-03-01\"}\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-i", "text", "sort { desc(2) }"], "a   1\nb  2\n");
    assert_eq!(run.stdout, "b  2\na   1\n", "{}", run.stderr);
    let run = hawk(&["-i", "csv", "-o", "csv", "sort { 'n' }:head(2)"], "n\n3\n007\n1\n2\n");
    assert_eq!(run.stdout, "n\n1\n2\n", "{}", run.stderr);
}

/// A decimal keeps the digits it was written with when YAML and TOML are read and
/// written, as it does for JSON, and when one is edited in place.
#[test]
fn yaml_and_toml_keep_the_digits_of_decimals() {
    let run = hawk(
        &["-i", "csv", "-o", "yaml", "--color", "never", "."],
        "id,amount\n1,577.10\n2,0.00\n",
    );
    assert_eq!(
        run.stdout, "- id: 1\n  amount: 577.10\n- id: 2\n  amount: 0.00\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-i", "yaml", "-o", "json", "."],
        "- amount: 577.10\n  more: {x: 1.50, y: [2.50, 1e3]}\n",
    );
    assert_eq!(
        run.stdout, "{\"amount\":577.10,\"more\":{\"x\":1.50,\"y\":[2.50,1000.0]}}\n",
        "{}",
        run.stderr
    );
    let run = hawk(
        &["-i", "toml", "-o", "json", "."],
        "amount = 577.10\n[a]\nb = [0.10, 1e3]\n",
    );
    assert_eq!(
        run.stdout, "{\"amount\":577.10,\"a\":{\"b\":[0.10,1000.0]}}\n",
        "{}",
        run.stderr
    );
    let dir = dir("edit_decimals");
    let path = file(&dir, "p.yaml", "# prices\n- amount: 577.10 # kept\n");
    let run = hawk(
        &[
            &format!("update(function(r) r.amount = r.amount * 2 end):write('{path}')"),
            &path,
        ],
        "",
    );
    assert_eq!(run.stderr, "");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "# prices\n- amount: 1154.20 # kept\n"
    );
}

/// An object read from its text as its fields are used gives what `serde_json` gives
/// for the same object read whole, as an item of an array, and fails where it fails.
#[test]
fn json_objects_read_lazily_match_those_read_whole() {
    let documents = [
        r#"{}"#,
        r#"{ "a" : 1 , "b":[1,2,{"c":null}] }"#,
        r#"{"s":"x\"y\\z\/\b\f\n\r\té😀","plain":"café ok"}"#,
        r#"{"n":[0,-0,1.50,1e3,1E-2,-12.5e+2,12345678901234567890,123456789012345678901234567890.25]}"#,
        r#"{"t":true,"f":false,"z":null,"e":"","o":{},"l":[]}"#,
        r#"{"dup":1,"dup":2}"#,
        r#"{"a\"b":1}"#,
        r#"{"deep":[[[[[[[[[[1]]]]]]]]]]}"#,
        "{\"multi\":\n  [1,\n   2]\n}",
        r#"{"a":1,}"#,
        r#"{"a":01}"#,
        r#"{"a":"\x"}"#,
        r#"{"a":tru}"#,
        r#"{"a" 1}"#,
        r#"{"a":1.}"#,
        "{\"a\":\"tab\there\"}",
        r#"{"a":1} x"#,
    ];
    for document in documents {
        let lazy = hawk(
            &["-i", "json", "-o", "json", "--compact", "."],
            &format!("{document}\n"),
        );
        let whole = hawk(
            &["-i", "json", "-o", "json", "--compact", "."],
            &format!("[{document}]\n"),
        );
        assert_eq!(lazy.stdout, whole.stdout, "{document}\n{}{}", lazy.stderr, whole.stderr);
        assert_eq!(
            lazy.success, whole.success,
            "{document}\n{}{}",
            lazy.stderr, whole.stderr
        );
        let named = hawk(&["-i", "json", "-o", "csv", "{ 'a', 'n' }"], &format!("{document}\n"));
        let read = hawk(&["-i", "json", "-o", "csv", "{ 'a', 'n' }"], &format!("[{document}]\n"));
        assert_eq!(named.stdout, read.stdout, "{document}");
    }
}

/// A CSV input larger than a chunk is read by several threads, and gives what one
/// thread gives: rows, their order and numbers, and the answers of every kind of stage,
/// whatever its quoting, line ends and widths.
#[test]
fn csv_read_by_threads_matches_one_thread() {
    let dir = dir("csv_threads");
    let mut csv = String::from("id,name,qty,amount,note\n");
    for id in 0..120_000u64 {
        let note = match id % 9 {
            0 => "\"a, quoted\nnote\"".to_string(),
            1 => "\"say \"\"hi\"\"\"".to_string(),
            2 => String::new(),
            3 => "plain".to_string(),
            _ => format!("n{}", id % 97),
        };
        let qty = if id % 13 == 0 {
            String::new()
        } else {
            (id % 100).to_string()
        };
        let end = if id % 5 == 0 { "\r\n" } else { "\n" };
        let extra = match id {
            77_777 => ",w".repeat(200),
            id if id % 1001 == 0 => ",extra".to_string(),
            _ => String::new(),
        };
        csv.push_str(&format!(
            "{id},c{},{qty},{}.{:02},{note}{extra}{end}",
            id % 31,
            id % 997,
            id % 100
        ));
    }
    csv.push_str("120000,last,1,1.00,end");
    let path = file(&dir, "t.csv", &csv);
    let headerless = file(&dir, "h.csv", &csv[csv.find('\n').unwrap() + 1..]);
    let tsv = file(&dir, "t.tsv", &csv.replace(',', "\t"));
    let stray = file(&dir, "s.csv", &format!("{csv}\n120001,ab\"c,1,1.00,x\n"));
    let programs = [
        "select { n = count() }",
        "where |qty > 50| { 'id', 'note', r = |at.row| }",
        "where |qty > 50| { s = sum('amount'), n = count() }",
        "select { 'name', n = count(), s = sum('amount'), m = max('qty') }:sort { 'name' }",
        "where |note == 'plain'|:head(3)",
        "where(function(r) return r.id % 7 == 0 end) { 'id', r = |at.row| }",
        "where |qty > 98 and amount < 10| { 'id', 'qty', 'amount' }",
    ];
    for program in programs {
        for (args, file) in [
            (vec![], &path),
            (vec!["--no-header"], &headerless),
            (vec![], &tsv),
            (vec![], &stray),
        ] {
            if args.contains(&"--no-header") && program.contains('\'') {
                continue;
            }
            let run = |threads: &str| {
                let mut all = vec!["-j", threads, "-o", "csv"];
                all.extend(&args);
                all.extend([program, file.as_str()]);
                hawk(&all, "")
            };
            let (one, many) = (run("1"), run("8"));
            assert!(one.success, "{program} {file}\n{}", one.stderr);
            // The rows with extra fields are counted once each, however they were read.
            assert_eq!(many.stderr, one.stderr, "{program} {file}");
            assert_eq!(many.stdout, one.stdout, "{program} {file}\n{}", many.stderr);
        }
        let both = |threads: &str| hawk(&["-j", threads, "-o", "csv", program, &path, &path], "").stdout;
        assert_eq!(both("8"), both("1"), "{program} twice");
    }
    let rows = hawk(
        &["-j", "8", "--no-header", "-o", "csv", "{ n = count() }", &headerless],
        "",
    );
    assert_eq!(rows.stdout, "n\n120001\n", "{}", rows.stderr);
}

#[test]
fn ndjson_read_by_threads_matches_one_thread() {
    let dir = dir("ndjson_threads");
    let mut lines = String::new();
    for id in 0..150_000u64 {
        let note = match id % 7 {
            0 => r#""say \"hi\"""#.to_string(),
            1 => "\"caf\u{e9}\"".to_string(),
            2 => "null".to_string(),
            3 => r#"{"deep":[1,2,{"x":"y"}]}"#.to_string(),
            _ => format!("\"n{}\"", id % 97),
        };
        let end = if id % 5 == 0 { "\r\n" } else { "\n" };
        let blank = if id % 1001 == 0 { "\n  \n" } else { "" };
        lines.push_str(&format!(
            "{{\"id\":{id}, \"name\":\"c{}\",\"qty\":{},\"amount\":{}.{:02},\"note\":{note}}}{end}{blank}",
            id % 31,
            id % 100,
            id % 997,
            id % 100
        ));
    }
    let whole = file(&dir, "t.json", &lines);
    let last = file(
        &dir,
        "l.json",
        &format!("{lines}{{\"id\":150000,\"name\":\"z\",\"qty\":1,\"amount\":1.00,\"note\":\"x\"}}"),
    );
    // Part of the way in, documents over several lines, a line of two documents, a
    // document that is not an object and a name with an escape.
    let at = lines.len() * 2 / 3;
    let at = at + lines[at..].find('\n').unwrap() + 1;
    let odd = format!(
        "{}{{\n  \"id\": -1,\n  \"name\": \"p\", \"qty\": 99, \"amount\": 2.50, \"note\": \"pretty\"\n}}\n{{\"id\":-2,\"name\":\"q\",\"qty\":98,\"amount\":1,\"note\":\"a\"}} {{\"id\":-3,\"name\":\"q\",\"qty\":97,\"amount\":1,\"note\":\"b\"}}\n[1,2]\n{{\"id\":-4,\"name\":\"q\",\"q\\u0074y\":96,\"amount\":1,\"note\":\"c\"}}\n{}",
        &lines[..at],
        &lines[at..]
    );
    let odd = file(&dir, "o.json", &odd);
    // A field missing from some rows, which Lua may then find as a global.
    let gaps = file(
        &dir,
        "g.json",
        &lines
            .lines()
            .enumerate()
            .map(|(row, line)| match row % 4999 {
                0 => line.replace("\"qty\":", "\"other\":"),
                _ => line.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let programs = [
        "select { n = count() }",
        "where |qty > 50| { 'id', 'note', r = |at.row| }",
        "where |qty > 50| { s = sum('amount'), n = count() }",
        "select { 'name', n = count(), s = sum('amount'), m = max('qty') }:sort { 'name' }",
        "where |note == 'n5'|:head(3)",
        "where(function(r) return r.id % 7 == 0 end) { 'id', r = |at.row| }",
        "where |qty > 98 and amount < 10| { 'id', 'qty', 'amount' }",
    ];
    for program in programs {
        for file in [&whole, &last, &odd, &gaps] {
            let run = |threads: &str| hawk(&["-j", threads, "-o", "csv", "-v", "qty=1000", program, file], "");
            let (one, many) = (run("1"), run("8"));
            assert_eq!(many.stderr, one.stderr, "{program} {file}");
            assert_eq!(many.stdout, one.stdout, "{program} {file}\n{}", many.stderr);
        }
        let both = |threads: &str| hawk(&["-j", threads, "-o", "csv", program, &whole, &whole], "").stdout;
        assert_eq!(both("8"), both("1"), "{program} twice");
    }
    // An error after the threads stop gives its line from the start of the input.
    let broken = file(&dir, "b.json", &format!("{}{{\"id\":\n", &lines[..at]));
    let error = hawk(&["-j", "8", ".", &broken], "");
    let line = lines[..at].matches('\n').count() + 2;
    assert!(
        error.stderr.contains(&format!("at line {line} column 0")),
        "{}",
        error.stderr
    );
}

/// A sort of rows that threads wrote with their keys gives what one thread gives: with
/// text, nulls and both directions, with a decimal a thread cannot hold as a key, which
/// leaves its chunk to the sort as records, with keys that bytes cannot order, and with
/// stages before and after it.
#[test]
fn rows_sorted_by_threads_match_one_thread() {
    let dir = dir("sorted_threads");
    let (mut csv, mut json) = (String::from("id,name,qty,amount,note,x\n"), String::new());
    for id in 0..120_000u64 {
        let note = match id % 6 {
            0 => "a, quoted \"note\"".to_string(),
            1 => "caf\u{e9}".to_string(),
            2 => String::new(),
            _ => format!("n{}", id % 97),
        };
        let qty = if id % 13 == 0 {
            String::new()
        } else {
            (id % 100).to_string()
        };
        let amount = match id {
            90_001 => "123456789012345678901.5".to_string(),
            id => format!("{}.{:02}", id % 997, id % 100),
        };
        // Floats and whole numbers too large for a float to hold exactly.
        let x = match id % 5 {
            0 => format!("{}", 9_007_199_254_740_993u64 + id % 7),
            _ => format!("{}e0", id % 89),
        };
        csv.push_str(&format!(
            "{id},c{},{qty},{amount},\"{}\",{x}\n",
            id % 31,
            note.replace('"', "\"\"")
        ));
        let qty = if qty.is_empty() { "null".to_string() } else { qty };
        json.push_str(&format!(
            "{{\"id\":{id},\"name\":\"c{}\",\"qty\":{qty},\"amount\":{amount},\"note\":{},\"x\":{x}}}\n",
            id % 31,
            serde_json::to_string(&note).unwrap()
        ));
    }
    let csv = file(&dir, "t.csv", &csv);
    let json = file(&dir, "t.json", &json);
    let programs = [
        "sort { 'amount', 'id' }",
        "sort { desc 'note', 'id' }",
        "sort { nulls_first 'qty', desc 'id' }",
        "sort { 'x', 'id' }",
        "sort { 'name', desc 'amount' }:head(10)",
        "sort { 'qty' }:head(70000)",
        "sort { 'amount', 'id' }:select { 'id', t = |id * amount| }",
        "sort { desc 'amount', 'id' }:where |qty > 50|",
        "where |qty > 50|:sort { 'note', 'id' }",
        "head(50000):sort { desc 'amount', 'id' }",
        "select { 'id', 'qty' }:sort { 'qty', 'id' }",
        "sort { 'id' }:skip(119990)",
    ];
    for program in programs {
        for input in [&csv, &json] {
            for output in ["csv", "tsv", "json"] {
                let run = |threads: &str| hawk(&["-j", threads, "-o", output, program, input], "");
                let (one, many) = (run("1"), run("8"));
                assert_eq!(one.stderr, "", "{program} {input} {output}");
                assert_eq!(many.stdout, one.stdout, "{program} {input} {output}\n{}", many.stderr);
                assert_eq!(many.code, one.code, "{program} {input} {output}");
            }
        }
    }
}

/// The rows of a Parquet file that its row groups' threads write give what one thread
/// writes, with nulls, text that needs quoting, a decimal a native test is unsure of, and
/// stages that stop early.
#[test]
fn parquet_rows_written_by_threads_match_one_thread() {
    let dir = dir("parquet_written");
    let out = dir.join("t.parquet").to_str().unwrap().to_string();
    let mut csv = String::from("id,name,qty,amount,note\n");
    for id in 0..200_000u64 {
        let note = match id % 6 {
            0 => "a, quoted \"note\"".to_string(),
            1 => "caf\u{e9}".to_string(),
            2 => String::new(),
            _ => format!("n{}", id % 97),
        };
        let qty = if id % 13 == 0 {
            String::new()
        } else {
            (id % 100).to_string()
        };
        // A decimal too large for 18 digits, which a native test is unsure of.
        let amount = match id {
            30_001 => "123456789012345678901.5".to_string(),
            id => format!("{}.{:02}", id % 997, id % 100),
        };
        csv.push_str(&format!(
            "{id},c{},{qty},{amount},\"{}\"\n",
            id % 31,
            note.replace('"', "\"\"")
        ));
    }
    let run = hawk(&["-i", "csv", &format!("write('{out}')")], &csv);
    assert_eq!(run.stderr, "");
    let programs = [
        "where |qty > 50| { 'id', 'note' }",
        "where |qty > 50| { 'id', t = |qty * amount| }",
        "where |amount > 900| { 'id', 'name', 'amount' }",
        ".",
        "where |qty == nil| { 'id', 'qty' }",
        "where |qty > 50|:head(70000)",
        "where |qty > 50|:skip(90000):head(5)",
        "select { 'id', 'note' }:skip(199998)",
    ];
    for program in programs {
        for output in ["csv", "tsv", "json"] {
            let run = |threads: &str| hawk(&["-j", threads, "-o", output, program, &out], "");
            let (one, many) = (run("1"), run("4"));
            assert_eq!(one.stderr, "", "{program} {output}");
            assert_eq!(many.stdout, one.stdout, "{program} {output}\n{}", many.stderr);
            assert_eq!(many.code, one.code, "{program} {output}");
        }
    }
}

#[test]
fn rows_written_by_threads_match_one_thread() {
    let dir = dir("written_threads");
    let (mut csv, mut json) = (String::from("id,name,qty,amount,note\n"), String::new());
    for id in 0..120_000u64 {
        let note = match id % 6 {
            0 => "a, quoted \"note\"".to_string(),
            1 => "caf\u{e9}".to_string(),
            2 => String::new(),
            _ => format!("n{}", id % 97),
        };
        // A decimal too large for 18 digits, which a native column is unsure of.
        let amount = match id {
            90_001 => "123456789012345678901.5".to_string(),
            id => format!("{}.{:02}", id % 997, id % 100),
        };
        csv.push_str(&format!(
            "{id},c{},{},{amount},\"{}\"\n",
            id % 31,
            id % 100,
            note.replace('"', "\"\"")
        ));
        json.push_str(&format!(
            "{{\"id\":{id},\"name\":\"c{}\",\"qty\":{},\"amount\":{amount},\"note\":{}}}\n",
            id % 31,
            id % 100,
            serde_json::to_string(&note).unwrap()
        ));
    }
    let csv = file(&dir, "t.csv", &csv);
    let json = file(&dir, "t.json", &json);
    let programs = [
        "where |qty > 50| { 'id', 'note' }",
        "where |qty > 50| { 'id', t = |qty * amount| }",
        "where |qty > 50|:where |amount < 100| { 'id', 'name', 'amount' }",
        ".",
        "where |qty > 98|",
        "where |qty > 50|:head(70000)",
        "where |qty > 50|:skip(30000):head(5)",
        "select { 'id', 'note' }:skip(119998)",
        "where |qty > 50| { 'id' }:where |id % 2 == 0|",
        "{ empty = |qty > 1000| }",
    ];
    for program in programs {
        for input in [&csv, &json] {
            for output in ["csv", "tsv", "json"] {
                let run = |threads: &str| hawk(&["-j", threads, "-o", output, program, input], "");
                let (one, many) = (run("1"), run("8"));
                assert_eq!(one.stderr, "", "{program} {input} {output}");
                assert_eq!(many.stdout, one.stdout, "{program} {input} {output}\n{}", many.stderr);
                assert_eq!(many.code, one.code, "{program} {input} {output}");
            }
        }
    }
}

#[test]
fn from_makes_a_stream_of_the_rows_of_a_table() {
    // Columns come in the order they first appear, and a row without one has a null.
    let run = hawk(
        &[
            "-o",
            "csv",
            "from { { id = 1, name = 'a' }, { id = 2, extra = true }, { name = 'c' } }",
        ],
        "",
    );
    assert_eq!(run.stdout, "id,name,extra\n1,a,\n2,,true\n,c,\n", "{}", run.stderr);
    let run = hawk(
        &[
            "-o",
            "json",
            "from { { id = 1, tags = { 'x', 'y' }, at = { city = 'Rome' } } }",
        ],
        "",
    );
    assert_eq!(
        run.stdout, "{\"id\":1,\"tags\":[\"x\",\"y\"],\"at\":{\"city\":\"Rome\"}}\n",
        "{}",
        run.stderr
    );
    // A table of named fields alone is one row, and `select {}` keeps every column.
    let run = hawk(&["-o", "csv", "from({ a = 'x', b = 'y' }):select {}"], "");
    assert_eq!(run.stdout, "a,b\nx,y\n", "{}", run.stderr);
    // It is a stream like any other, and output is JSON unless chosen.
    let run = hawk(
        &["from { { id = 1, qty = 3 }, { id = 2, qty = 9 } }:where |qty > 5| { 'id' }"],
        "",
    );
    assert_eq!(run.stdout, "{\"id\":2}\n", "{}", run.stderr);
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "input:join(from { { customer = 'a', city = 'Rome' } }, 'customer')",
        ],
        "customer,amount\na,10\nb,5\n",
    );
    assert_eq!(run.stdout, "customer,amount,city\na,10,Rome\n", "{}", run.stderr);
    let run = hawk(
        &[
            "-o",
            "csv",
            "local f = from { { a = 1 } }; f:write(); f:select { b = 'a' }:write()",
        ],
        "",
    );
    assert_eq!(run.stdout, "a\n1\nb\n1\n", "{}", run.stderr);
    assert_eq!(hawk(&["from {}"], "").stdout, "");
    let error = failure(&["from { { 1, 2 } }"], "");
    assert!(error.contains("from: row 1 is a list"), "{error}");
    let error = failure(&["from { { a = 1 }, 'b' }"], "");
    assert!(error.contains("from: row 2 is string"), "{error}");
}

/// A store's program, with `DIR` replaced by the path of `dir`.
fn stored(dir: &Path, program: &str) -> Run {
    let program = program.replace("DIR", &format!("{:?}", dir.join("shop").display().to_string()));
    hawk(&[&program], "")
}

const ORDER: &str = r#"
    local order = schema({
      id     = types.integer { serial = true },
      name   = types.text,
      qty    = types.integer { min = 1, default = 1 },
      total  = types.integer { generated = |qty * 10| },
    }, { key = "id" })
"#;

#[test]
fn a_store_keeps_its_rows_and_undoes_a_failed_transaction() {
    let dir = dir("store_rows");
    let program = format!(
        r#"{ORDER}
        local shop = store(DIR)
        local orders = shop:table("orders", order)
        print(orders:insert {{ name = "ann" }}.total, orders:insert {{ name = "bob", qty = 2 }}.id)
        local function first(ok, error) print(ok, (tostring(error):match("[^\n]*"))) end
        first(pcall(orders.insert, orders, {{ id = 1, name = "again" }}))
        orders:update {{ id = 2, qty = 3 }}
        first(pcall(shop.transaction, shop, function()
          orders:insert {{ name = "cy" }}
          orders:delete(1)
          error("stop", 0)
        end))
        print(orders:get(1).name, orders:get(3), orders:delete(9))
        orders:rows():write()
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "10\t2\nfalse\truntime error: orders: a row has this key\nfalse\truntime error: stop\nann\tnil\tfalse\n\
         {\"id\":1,\"name\":\"ann\",\"qty\":1,\"total\":10}\n{\"id\":2,\"name\":\"bob\",\"qty\":3,\"total\":30}\n"
    );
    let program = format!(
        r#"{ORDER}
        local orders = store(DIR):table("orders", order)
        print(orders:insert {{ name = "cy" }}.id, orders:get {{ id = 2 }}.qty)
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "3\t3\n");
}

const USER: &str = r#"
    local user = schema({
      id    = types.integer { serial = true },
      email = types.optional(types.text),
      name  = types.text,
    }, { key = "id", unique = { { "email", where = |email ~= nil| } }, index = { "name" } })
    local function first(ok, error) print(ok, (tostring(error):match("[^\n]*"))) end
"#;

#[test]
fn a_unique_index_refuses_a_second_row_with_its_values() {
    let dir = dir("store_unique");
    let program = format!(
        r#"{USER}
        local shop = store(DIR)
        local users = shop:table("users", user)
        users:insert {{ email = "a@x", name = "ann" }}
        first(pcall(users.insert, users, {{ email = "a@x", name = "bob" }}))
        users:insert {{ name = "cy" }}
        users:insert {{ name = "dee" }}
        users:update {{ id = 1, email = "b@x" }}
        users:insert {{ email = "a@x", name = "eve" }}
        first(pcall(users.update, users, {{ id = 5, email = "b@x" }}))
        first(pcall(users.update, users, |name ~= "ann"|, {{ email = "c@x" }}))
        first(pcall(shop.transaction, shop, function()
          users:delete(1)
          users:update {{ id = 5, email = "b@x" }}
          error("stop", 0)
        end))
        users:rows():write()
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "false\truntime error: users: a row has this email\n\
         false\truntime error: users: a row has this email\n\
         false\truntime error: users: a row has this email\n\
         false\truntime error: stop\n\
         {\"id\":1,\"email\":\"b@x\",\"name\":\"ann\"}\n\
         {\"id\":3,\"email\":null,\"name\":\"cy\"}\n\
         {\"id\":4,\"email\":null,\"name\":\"dee\"}\n\
         {\"id\":5,\"email\":\"a@x\",\"name\":\"eve\"}\n"
    );
    // The index is kept with the rows, so it holds once the store is opened again.
    let program = format!(
        r#"{USER}
        local users = store(DIR):table("users", user)
        first(pcall(users.insert, users, {{ email = "b@x", name = "fay" }}))
        users:delete(1)
        print(users:insert {{ email = "b@x", name = "fay" }}.id)
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    // A serial number is taken by the insert that fails, as a sequence's is in SQL.
    assert_eq!(run.stdout, "false\truntime error: users: a row has this email\n7\n");
}

#[test]
fn a_unique_index_without_a_filter_holds_one_null() {
    let program = r#"
        local s = schema({ id = types.integer, code = types.optional(types.text) }, { key = "id", unique = "code" })
        local t = store():table("t", s)
        t:insert { id = 1 }
        print(pcall(t.insert, t, { id = 2 }))
    "#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    assert!(
        run.stdout.starts_with("false\truntime error: t: a row has this code"),
        "{}",
        run.stdout
    );
}

#[test]
fn an_index_added_to_a_schema_is_built_from_the_rows() {
    let dir = dir("store_index_added");
    let plain = r#"local s = schema({ id = types.integer, code = types.text }, { key = "id" })"#;
    let program = format!(
        r#"{plain}
        local t = store(DIR):table("t", s)
        t:insert {{ id = 1, code = "a" }}
        t:insert {{ id = 2, code = "a" }}
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    let unique = r#"local s = schema({ id = types.integer, code = types.text }, { key = "id", unique = "code" })"#;
    let run = stored(&dir, &format!("{unique}\nstore(DIR):table(\"t\", s)"));
    assert!(!run.success);
    assert!(
        run.stderr
            .contains("t: cannot build the unique index on code, as two rows have the same values"),
        "{}",
        run.stderr
    );
    let program = format!(
        r#"{plain}
        local t = store(DIR):table("t", s)
        t:update {{ id = 2, code = "b" }}
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    let program = format!(
        r#"{unique}
        local t = store(DIR):table("t", s)
        print(pcall(t.insert, t, {{ id = 3, code = "b" }}))
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    assert!(
        run.stdout.starts_with("false\truntime error: t: a row has this code"),
        "{}",
        run.stdout
    );
}

#[test]
fn a_column_table_drops_its_rows_before_a_time_and_keeps_that_on_disk() {
    let dir = dir("column-drop");
    let declared = r#"
        local shop = store(DIR)
        local events = shop:table("events", schema { ts = types.timestamp, n = types.integer }, { engine = "columns", order = "ts" })
        local function failed(f)
          local _, message = pcall(f)
          print((tostring(message):match "[^\n]*"))
        end
        local function ns()
          local seen = {}
          events:rows():each(function(r) seen[#seen + 1] = r.n end)
          print(table.concat(seen, " "))
        end
    "#;
    let program = format!(
        r#"{declared}
        for day = 1, 9 do
          events:append {{ ts = string.format("2026-12-%02dT12:00:00Z", day), n = day }}
          events:freeze()
        end
        events:append {{ ts = "2026-12-10T12:00:00Z", n = 10 }}
        print(#events, events:drop {{ before = "2026-12-04T00:00:00Z" }}, #events)
        print(events:drop {{ before = "2026-12-01T00:00:00Z" }})
        failed(function() events:drop {{ after = 1 }} end)
        failed(function() events:drop {{ before = "soon" }} end)
        local lines = shop:table("lines", schema {{ line = types.text }}, {{ engine = "columns" }})
        lines:append {{ {{ line = "a" }}, {{ line = "b" }} }}
        failed(function() lines:drop {{ before = "a" }} end)
        print(lines:drop(), #lines)
        ns()
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "10\t3\t7",
            "0",
            "runtime error: events: drop takes { before = value }, or nothing to drop every row",
            "runtime error: events: \"soon\" is not a timestamp",
            "runtime error: lines: rows are dropped by their order, and the table has none",
            "2\t0",
            "4 5 6 7 8 9 10",
        ]
    );
    let run = stored(
        &dir,
        &format!("{declared}\nns()\nprint(events:drop {{ before = \"2026-12-09T13:00:00Z\" }})\nns()"),
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "4 5 6 7 8 9 10\n6\n10\n");
    let run = stored(&dir, &format!("{declared}\nns()\nprint(events:drop(), #events)"));
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "10\n1\t0\n");
}

#[test]
fn a_column_table_gives_its_rows_in_order_and_refuses_one_too_late() {
    let program = r#"
        local event = schema { ts = types.integer, host = types.text, ms = types.number }
        local shop = store()
        local events = shop:table("events", event, { engine = "columns", order = "ts" })
        local function show(stream) stream:each(function(row) print(row.ts, row.host, row.ms) end) end
        local function count(stream)
          local n = 0
          stream:each(function() n = n + 1 end)
          return n
        end
        local function failed(f)
          local _, message = pcall(f)
          print((tostring(message):match "[^\n]*"))
        end
        -- More than a block, appended out of order, is sorted as it is frozen.
        local rows = {}
        for i = 70000, 1, -1 do rows[#rows + 1] = { ts = i, host = "h" .. (i % 3), ms = i % 10 } end
        print(events:append(rows), #events)
        -- The delta is sorted as it is read.
        print(events:append { { ts = 70010, host = "b", ms = 1 }, { ts = 70005, host = "a", ms = 2 } })
        show(events:rows():where |ts >= 69999|)
        print(count(events:rows()))
        -- A late row goes into the block it falls in, after the rows of its value.
        print(events:append { ts = 69000, host = "late", ms = 0 }, #events)
        show(events:rows():where |ts >= 68999 and ts <= 69000|)
        failed(function() events:append { ts = 70020, host = "x", ms = "slow" } end)
        -- A stream's rows are packed as they come: all or none, and after those there are.
        local big = shop:table("big", event, { engine = "columns", order = "ts" })
        big:append { ts = 500, host = "first", ms = 0 }
        local from = {}
        for i = 1, 150000 do from[i] = { ts = (i * 7) % 150000, ms = i } end
        local other = shop:table("other_rows", schema { ts = types.integer, ms = types.any }, { engine = "columns" })
        other:append(from)
        print(big:append(other:rows():select { "ts", host = |"s"|, "ms" }), #big)
        show(big:rows():where |ts == 500|)
        show(big:rows():head(2))
        failed(function() big:append(other:rows():select { ts = |ts + 200000|, host = |"s"|, ms = |ms > 149999 and "bad" or 1| }) end)
        print(#big)
        -- A transaction that fails takes its appends back.
        pcall(shop.transaction, shop, function()
          events:append { ts = 80000, host = "x", ms = 1 }
          error("no")
        end)
        print(#events)
        -- A read sees the rows as they were when it began.
        local seen = 0
        events:rows():each(function(row)
          seen = seen + 1
          if seen == 1 then
            events:freeze()
            events:append { ts = 90000, host = "y", ms = 1 }
          end
        end)
        print(seen, #events)
        local lines = shop:table("lines", schema { line = types.text }, { engine = "columns" })
        lines:append { { line = "b" }, { line = "a" } }
        show(lines:rows():select { ts = |line|, host = |line|, ms = |0| })
        failed(function() shop:table("events", event, { engine = "columns" }) end)
        failed(function() shop:table("other", event, { engine = "graph" }) end)
        failed(function() shop:table("other", event, { order = "ts" }) end)
        failed(function() shop:table("other", event, { engine = "columns", order = "when" }) end)
        failed(function() shop:table("other", schema({ id = types.integer }, { key = "id", index = { "id" } }), { engine = "columns" }) end)
        failed(function() shop:table("other", schema({ id = types.optional(types.integer) }, { key = "id" }), { engine = "columns" }) end)
    "#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "70000\t70000",
            "2",
            "69999\th0\t9",
            "70000\th1\t0",
            "70005\ta\t2",
            "70010\tb\t1",
            "70002",
            "1\t70003",
            "68999\th2\t9",
            "69000\th0\t0",
            "69000\tlate\t0",
            r#"the rows do not fit the schema: ms: "slow" is not a number"#,
            "150000\t150001",
            "500\tfirst\t0",
            "500\ts\t21500",
            "0\ts\t150000",
            "1\ts\t107143",
            r#"the rows do not fit the schema: ms: "bad" is not a number"#,
            "150001",
            "70003",
            "70003\t70004",
            "b\tb\t0",
            "a\ta\t0",
            "runtime error: table: events: the table is declared already",
            r#"runtime error: table: engine is "rows" or "columns", not "graph""#,
            r#"runtime error: table: order is for a column table, which engine = "columns" makes; a table of rows is in key order"#,
            "runtime error: table: other: order names when, which is not a field of the schema",
            "runtime error: table: other: a column table has no index, so its schema names none",
            "runtime error: table: other: the key names id, which may be missing, so it could not name a row",
        ]
    );
}

#[test]
fn a_store_on_disk_keeps_its_column_tables() {
    let directory = dir("columns_on_disk").join("shop");
    let run = |program: &str| {
        let program = format!(
            r#"local shop = store("{}")
            local event = schema {{ ts = types.integer, day = types.date, name = types.optional(types.text) }}
            local function events() return shop:table("events", event, {{ engine = "columns", order = "ts" }}) end
            {program}"#,
            directory.display()
        );
        hawk(&[&program], "")
    };
    let ok = |program: &str| {
        let run = run(program);
        assert!(run.success, "{}", run.stderr);
        run.stdout
    };
    let made = ok(r#"
        local t = events()
        local rows = {}
        for i = 1, 70000 do rows[i] = { ts = i, day = date("2026-01-02"), name = i % 2 == 0 and "even" or nil } end
        print(t:append(rows), #t)
        t:append { ts = 70002, day = date("2026-01-03") }
        t:append { ts = 70001, day = date("2026-01-03"), name = "late" }
        print(pcall(function()
          shop:transaction(function()
            t:append { ts = 80000, day = date("2026-01-03") }
            t:freeze()
            error("no")
          end)
        end))
        print(#t)
        local changes = 0
        shop:on_commit(function(tx) for _ in tx:changes() do changes = changes + 1 end end)
        t:append { ts = 70003, day = date("2026-01-03") }
        print(changes, #t)"#);
    assert!(made.starts_with("70000\t70000\nfalse\t"), "{made}");
    assert!(made.ends_with("\n70002\n0\t70003\n"), "{made}");
    let read = r#"
        local t = events()
        print(#t)
        t:rows():select { n = count(), s = sum("ts"), names = count("name"), d = max("day") }:write()
        t:rows():where(|ts > 69999|):write()"#;
    let expected = "70003\n{\"n\":70003,\"s\":2450245006,\"names\":35001,\"d\":\"2026-01-03\"}\n\
        {\"ts\":70000,\"day\":\"2026-01-02\",\"name\":\"even\"}\n\
        {\"ts\":70001,\"day\":\"2026-01-03\",\"name\":\"late\"}\n\
        {\"ts\":70002,\"day\":\"2026-01-03\",\"name\":null}\n\
        {\"ts\":70003,\"day\":\"2026-01-03\",\"name\":null}\n";
    assert_eq!(ok(read), expected);
    ok("shop:checkpoint()");
    assert_eq!(ok(read), expected);
    ok("local t = events() t:freeze() shop:checkpoint()");
    assert_eq!(ok(read), expected);
    let base = ok(&format!(
        "events() print(shop:base('{}'))",
        directory.with_extension("bases").display()
    ));
    assert!(base.ends_with(".base\n"), "{base}");
    ok("events():append { ts = 5, day = date('2026-01-01'), name = 'late' }");
    let late = "local t = events() print(#t) t:rows():where(|ts <= 6|):select { 'ts', 'name' }:write()";
    let expected = "70004\n{\"ts\":1,\"name\":null}\n{\"ts\":2,\"name\":\"even\"}\n{\"ts\":3,\"name\":null}\n{\"ts\":4,\"name\":\"even\"}\n{\"ts\":5,\"name\":null}\n{\"ts\":5,\"name\":\"late\"}\n{\"ts\":6,\"name\":\"even\"}\n";
    assert_eq!(ok(late), expected);
    for (options, schema) in [
        ("engine = 'columns'", "event"),
        ("engine = 'columns', order = 'ts'", "schema { ts = types.integer }"),
    ] {
        let refused = run(&format!("shop:table('events', {schema}, {{ {options} }})")).stderr;
        assert!(
            refused.contains("the schema or order of a column table cannot change"),
            "{refused}"
        );
    }
    let refused = run("shop:table('events', schema({ id = types.integer }, { key = 'id' }))").stderr;
    assert!(
        refused.contains("the store holds a column table of this name"),
        "{refused}"
    );
    let refused = run("shop:table('rows', schema({ id = types.integer }, { key = 'id' })) print('made')");
    assert_eq!(refused.stdout, "made\n");
    let refused = run("shop:table('rows', event, { engine = 'columns' })").stderr;
    assert!(
        refused.contains("the store holds a table of rows of this name"),
        "{refused}"
    );
}

#[test]
fn a_mirror_keeps_a_copy_of_column_tables() {
    let dir = dir("mirror_columns");
    let declared = r#"
        shop:table("orders", schema({ id = types.integer, qty = types.integer }, { key = "id" }))
        shop:table("events", schema { ts = types.integer, name = types.text }, { engine = "columns", order = "ts" })"#;
    let start = |name: &str, store: &str, address: &str| {
        let program = format!("shop = {store}\n{declared}\nserve('hawk://{address}'):store('shop', shop)");
        let running = Running::start(&dir, &format!("{name}.lua"), &program);
        let line = running.line("serving hawk://");
        let address = line.rsplit("hawk://").next().unwrap().to_string();
        (running, address)
    };
    let append = |address: &str, from: usize, to: usize| {
        let printed = asked(
            address,
            &format!(
                "shop:transaction(function(from, to)
                    local rows = {{}}
                    for i = from, to do rows[#rows + 1] = {{ ts = i, name = 'n' .. i }} end
                    events:append(rows)
                end, {from}, {to})"
            ),
        );
        assert_eq!(printed, "");
    };
    let total = "shop:run(function() return events:rows():select { n = count(), s = sum('ts') } end):write()";
    let (primary, address) = start("data", "store('data', { keep = '1d' })", "127.0.0.1:0");
    append(&address, 1, 70000);
    append(&address, 70001, 70010);
    let copied = format!("mirror('hawk://{address}/shop', 'copy', {{ name = 'copy' }})");
    let (mirror, copy) = start("copy", &copied, "127.0.0.1:0");
    until(&copy, total, "{\"n\":70010,\"s\":2450735055}");
    append(&address, 70011, 70011);
    until(&copy, total, "{\"n\":70011,\"s\":2450805066}");
    assert_eq!(asked(&address, "shop:transaction(function() events:freeze() end)"), "");
    append(&address, 70012, 70012);
    until(&copy, total, "{\"n\":70012,\"s\":2450875078}");
    let appended = format!("shop:transaction(function() events:append {{ ts = 80000, name = 'x' }} end) {total}");
    assert_eq!(asked(&copy, &appended), "{\"n\":70013,\"s\":2450955078}\n");
    mirror.stop();
    append(&address, 70013, 70013);
    let (_mirror, copy) = start("copy", &copied, "127.0.0.1:0");
    until(&copy, total, "{\"n\":70014,\"s\":2451025091}");
    // A drop rewrites the frozen blocks, which the mirror loads again.
    let dropped = "print(shop:transaction(function() return events:drop { before = 70005 } end))";
    assert_eq!(asked(&address, dropped), "70004\n");
    until(&copy, total, "{\"n\":10,\"s\":710081}");
    append(&address, 70014, 70014);
    until(&copy, total, "{\"n\":11,\"s\":780095}");
    drop(primary);
}

#[test]
fn a_mirror_keeps_the_deletes_and_upserts_of_a_keyed_column_table() {
    let dir = dir("mirror_keyed_columns");
    let declared = r#"
        facts = shop:table("facts", schema({ id = types.integer, ts = types.integer, qty = types.integer }, { key = "id" }), { engine = "columns", order = "ts" })"#;
    let start = |name: &str, store: &str| {
        let program = format!("shop = {store}\n{declared}\nserve('hawk://127.0.0.1:0'):store('shop', shop)");
        let running = Running::start(&dir, &format!("{name}.lua"), &program);
        let line = running.line("serving hawk://");
        let address = line.rsplit("hawk://").next().unwrap().to_string();
        (running, address)
    };
    let total = "shop:run(function() return facts:rows():select { n = count(), s = sum('qty') } end):write()";
    let (primary, address) = start("data", "store('data', { keep = '1d' })");
    let load = "shop:transaction(function()
        local rows = {}
        for i = 1, 70000 do rows[i] = { id = i, ts = i, qty = 1 } end
        facts:append(rows)
    end)";
    assert_eq!(asked(&address, load), "");
    let copied = format!("mirror('hawk://{address}/shop', 'copy', {{ name = 'copy' }})");
    let (mirror, copy) = start("copy", &copied);
    until(&copy, total, "{\"n\":70000,\"s\":70000}");
    // Rows of frozen blocks are marked deleted, and an upsert replaces one.
    let changed = "print(shop:transaction(function()
        facts:upsert { id = 7, ts = 7, qty = 100 }
        return facts:delete { 1, 2, 3, 69999 }
    end))";
    assert_eq!(asked(&address, changed), "4\n");
    until(&copy, total, "{\"n\":69996,\"s\":70095}");
    mirror.stop();
    assert_eq!(
        asked(
            &address,
            "print(shop:transaction(function() return facts:delete(10) end))"
        ),
        "1\n"
    );
    let (_mirror, copy) = start("copy", &copied);
    until(&copy, total, "{\"n\":69995,\"s\":70094}");
    let refused = asked(
        &address,
        "shop:transaction(function() facts:append { id = 5, ts = 5, qty = 1 } end)",
    );
    assert!(refused.contains("facts: a row has this key"), "{refused}");
    drop(primary);
}

#[test]
fn keys_of_hawks_kinds_come_in_the_order_of_their_values() {
    let program = r#"
        local shop = store()
        local prices = shop:table("prices", schema({ price = types.decimal, n = types.integer }, { key = "price" }))
        local rows = {}
        for i = 1, 3000 do rows[#rows + 1] = { price = decimal(tostring(i % 2 == 0 and i or -i)) / 8, n = i } end
        prices:insert(rows)
        prices:insert { { price = 9.5625, n = 0 }, { price = decimal("0.10000000000000001"), n = 0 }, { price = 0.1, n = 0 } }
        local found = {}
        prices:rows():where(|price > -2 and price < 2|):each(function(row) found[#found + 1] = tostring(row.price) end)
        print(table.concat(found, " "))
        print(prices:rows():where(|price >= 0.1 and price <= 0.1|):explain())
        local function count(read) local n = 0; read:each(function() n = n + 1 end); return n end
        for _, test in ipairs { |price >= 0.1 and price <= 0.1|, |price > 100|, |price <= -0.125|, |price == 9.5| } do
          print(count(prices:rows():where(test)), count(prices:rows { index = false }:where(test)))
        end
        local times = shop:table("times", schema({ at = types.timestamp }, { key = "at" }))
        times:insert { { at = "2026-12-18T10:00:01Z" }, { at = "2026-12-18T10:00:00.9Z" }, { at = "1969-12-31T23:59:59.5Z" } }
        local at = {}
        times:rows():each(function(row) at[#at + 1] = tostring(row.at) end)
        print(table.concat(at, " "))
    "#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(
        lines[0],
        "-1.875 -1.625 -1.375 -1.125 -0.875 -0.625 -0.375 -0.125 0.1 0.10000000000000001 0.25 0.5 0.75 1 1.25 1.5 1.75"
    );
    assert!(
        lines[1].starts_with("prices by its key: price >= 0.1 and price <= 0.1, about 1 of its "),
        "{}",
        lines[1]
    );
    assert_eq!(&lines[2..6], ["2\t2", "1100\t1100", "1500\t1500", "1\t1"]);
    assert_eq!(
        lines[6],
        "1969-12-31T23:59:59.5Z 2026-12-18T10:00:00.9Z 2026-12-18T10:00:01Z"
    );
}

#[test]
fn a_read_of_a_table_takes_the_pages_of_a_range_of_its_keys_and_explains_how() {
    let program = r#"
        local shop = store()
        local t = shop:table("orders", schema({ id = types.integer, qty = types.integer }, { key = "id" }))
        local rows = {}
        for i = 1, 20000 do rows[#rows + 1] = { id = i, qty = i % 7 } end
        t:insert(rows)
        local r = shop:table("regional", schema({ region = types.text, id = types.integer }, { key = { "region", "id" } }))
        local regional = {}
        for i = 1, 6000 do regional[#regional + 1] = { region = ({ "eu", "us", "eu2" })[i % 3 + 1], id = i } end
        r:insert(regional)
        for _, read in ipairs {
          t:rows():where |id >= 100 and id < 200|,
          t:rows():where |id > 99.5 and id <= 120.5 and qty == 3|,
          t:rows():where |qty == 3|,
          t:rows { index = false }:where |id < 10|,
          r:rows():where |region == "eu" and id > 5000|,
          r:rows():where |region == "eu"|,
          r:rows():where |id < 10|,
        } do print(read:explain()) end
        -- The same rows come by a range as by every row, in key order.
        local function keys(read)
          local found = {}
          read:each(function(row) found[#found + 1] = (row.region or "") .. row.id end)
          return found
        end
        for _, case in ipairs {
          { t, |id >= 100 and id < 200| }, { t, |id > 99.5 and id <= 120.5 and qty == 3| }, { t, |id == 7| },
          { t, |id == 7.5| }, { t, |id > 19990| }, { r, |region == "eu" and id > 5000| }, { r, |region == "eu"| },
          { r, |region >= "eu" and region < "us"| },
        } do
          local by_range, by_rows = keys(case[1]:rows():where(case[2])), keys(case[1]:rows { index = false }:where(case[2]))
          print(#by_range, table.concat(by_range, ",") == table.concat(by_rows, ","))
        end
        print(t:delete |id > 19990|, t:update(|id >= 10 and id < 20|, { qty = 100 }))
        print(#keys(t:rows():where |id > 19990|), #keys(t:rows():where |qty == 100|))
    "#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    let starts = |line: &str, start: &str| assert!(line.starts_with(start), "{line}");
    starts(lines[0], "orders by its key: id >= 100 and id < 200, about 1 of its ");
    starts(
        lines[1],
        "orders by its key: id > 99.5 and id <= 120.5, about 1 of its ",
    );
    assert_eq!(
        lines[2],
        "orders, every row, as no test it starts with narrows the key, and the table has no index"
    );
    assert_eq!(lines[3], "orders, every row, as the read asks for every row");
    starts(
        lines[4],
        r#"regional by its key: region == "eu" and id > 5000, about 1 of its "#,
    );
    starts(lines[5], r#"regional by its key: region == "eu", about "#);
    assert_eq!(
        lines[6],
        "regional, every row, as no test it starts with narrows the key, and the table has no index"
    );
    assert_eq!(
        &lines[7..15],
        [
            "100\ttrue",
            "3\ttrue",
            "1\ttrue",
            "0\ttrue",
            "10\ttrue",
            "334\ttrue",
            "2000\ttrue",
            "4000\ttrue"
        ]
    );
    assert_eq!(&lines[15..], ["10\t10", "0\t10"]);
}

#[test]
fn explain_says_when_the_range_of_keys_would_read_every_page() {
    let program = r#"
        local shop = store()
        local t = shop:table("t", schema({ id = types.integer }, { key = "id" }))
        t:insert { id = 1 }
        print(t:rows():where(|id == 1|):explain())
    "#;
    let run = hawk(&[program], "");
    assert_eq!(
        run.stdout, "t, every row, as the range of keys would read all 1 of its pages\n",
        "{}",
        run.stderr
    );
}

#[test]
fn a_read_of_a_table_finds_its_rows_by_an_index_and_explains_how() {
    let program = r#"
        local s = schema({
          id = types.integer { serial = true },
          customer = types.text,
          qty = types.number,
          email = types.optional(types.text),
        }, { key = "id", index = { "customer", { "customer", "qty" } }, unique = { { "email", where = |email ~= nil| } } })
        local t = store():table("orders", s)
        local rows = {}
        for i = 1, 20000 do
          rows[#rows + 1] = { customer = "c" .. (i % 500), qty = (i % 2 == 0) and (i % 50) or (i % 50 + 0.0), email = (i % 3 == 0) and ("e" .. i) or nil }
        end
        t:insert(rows)
        for _, read in ipairs {
          t:rows():where |customer == "c7"|,
          t:rows():where |customer == "c7" and qty >= 40|,
          t:rows():where |40 < qty|,
          t:rows():where |customer > "c1"|,
          t:rows():where |email == "e99"|,
          t:rows { index = false }:where |customer == "c7"|,
          t:rows { index = "customer" }:where |customer >= "c1"|,
          source("-"),
        } do print(read:explain()) end
        local function failed(f)
          local _, message = pcall(f)
          print((tostring(message):match "[^\n]*"))
        end
        failed(function() return t:rows { index = "email" }:where(|qty > 1|):explain() end)
        failed(function() return t:rows { index = "nope" }:explain() end)
        -- The same rows come by an index as by every row, in key order.
        local function ids(read)
          local found = {}
          read:each(function(row) found[#found + 1] = row.id end)
          return found
        end
        for _, test in ipairs { |customer == "c7" and qty == 7|, |customer == "c7" and qty > 6.5|, |email == "e99"| } do
          local by_index, by_rows = ids(t:rows():where(test)), ids(t:rows { index = false }:where(test))
          print(#by_index, table.concat(by_index, ",") == table.concat(by_rows, ","))
        end
        print(t:update(|customer == "c7" and qty == 7|, { qty = 70 }), t:delete |customer == "c8"|)
        print(#ids(t:rows():where |customer == "c7" and qty == 70|), #ids(t:rows():where |customer == "c8"|))
    "#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert!(
        lines[0].starts_with(r#"orders by the index on customer: customer == "c7", about 1 of its "#),
        "{}",
        lines[0]
    );
    assert!(
        lines[1]
            .starts_with(r#"orders by the index on customer, qty: customer == "c7" and qty >= 40, about 1 of its "#),
        "{}",
        lines[1]
    );
    assert_eq!(
        lines[2],
        "orders, every row, as no test it starts with narrows the key or is of use to an index"
    );
    assert!(
        lines[3].starts_with("orders, every row, as the index on customer would read about"),
        "{}",
        lines[3]
    );
    assert!(
        lines[4].starts_with(r#"orders by the index on email: email == "e99", about 1 of its "#),
        "{}",
        lines[4]
    );
    assert_eq!(lines[5], "orders, every row, as the read asks for every row");
    assert!(
        lines[6].starts_with(r#"orders by the index on customer: customer >= "c1", about "#),
        "{}",
        lines[6]
    );
    assert_eq!(lines[7], "the stream reads no store's table");
    assert!(
        lines[8].contains("the index on email is of no use to the read"),
        "{}",
        lines[8]
    );
    assert!(
        lines[9].contains("no index is called nope; there are customer; customer, qty; email"),
        "{}",
        lines[9]
    );
    assert_eq!(&lines[10..13], ["40\ttrue", "40\ttrue", "1\ttrue"]);
    assert_eq!(&lines[13..], ["40\t40", "40\t0"]);
}

#[test]
fn a_schema_refuses_an_index_it_cannot_keep() {
    for (options, error) in [
        (r#"index = { "nope" }"#, r#"index { nope }: "nope" is not a field"#),
        (r#"index = { "tags" }"#, r#"index { tags }: "tags" is a list"#),
        (
            r#"unique = { { "id", where = function(r) return r.id > 1 end } }"#,
            "where is a lambda that hawk works out itself",
        ),
        (
            r#"unique = { { "id", where = |nope ~= nil| } }"#,
            r#"its test reads "nope", which is not a field"#,
        ),
        (r#"index = { "id", { "id" } }"#, "two indexes are on id"),
    ] {
        let program =
            format!("schema({{ id = types.integer, tags = types.list(types.text) }}, {{ key = \"id\", {options} }})");
        let run = hawk(&[&program], "");
        assert!(!run.success, "{options}");
        assert!(run.stderr.contains(error), "{options}: {}", run.stderr);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_store_replays_its_log_after_a_crash() {
    let dir = dir("store_crash");
    let program = format!(
        r#"{ORDER}
        local orders = store(DIR, {{ sync = "none" }}):table("orders", order)
        for i = 1, 500 do orders:insert {{ name = "n" .. i }} end
        orders:delete(7)
        local stat = io.open("/proc/self/stat")
        os.execute("kill -9 " .. stat:read("*n"))
        "#
    );
    let run = stored(&dir, &program);
    assert!(!run.success);
    assert!(dir.join("shop/log").metadata().unwrap().len() > 0);
    let program = format!(
        r#"{ORDER}
        local orders = store(DIR):table("orders", order)
        print(orders:get(7), orders:get(500).name)
        orders:rows():select {{ n = count(), q = sum("id") }}:write()
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "nil\tn500\n{\"n\":499,\"q\":125243}\n");
}

#[test]
fn a_store_table_is_read_as_it_was_when_the_stream_began() {
    let dir = dir("store_version");
    let program = format!(
        r#"{ORDER}
        local orders = store(DIR, {{ sync = "none" }}):table("orders", order)
        for i = 1, 3000 do orders:insert {{ name = "n" .. i }} end
        orders:rows():where(function(row)
          orders:delete(row.id + 1)
          return row.id <= 2
        end):select {{ "id" }}:write()
        orders:rows():select {{ n = count() }}:write()
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "{\"id\":1}\n{\"id\":2}\n{\"n\":1}\n");
}

#[test]
fn a_store_table_takes_a_new_field_with_its_default() {
    let dir = dir("store_evolve");
    let program = format!(
        r#"{ORDER}
        store(DIR):table("orders", order):insert {{ name = "ann" }}
        "#
    );
    assert!(stored(&dir, &program).success);
    let program = r#"
        local order = schema({
          id     = types.integer { serial = true },
          name   = types.text,
          qty    = types.integer,
          status = types.enum { "new", "paid" } { default = "new" },
          total  = types.integer { generated = |qty * 100| },
        }, { key = "id" })
        local orders = store(DIR):table("orders", order)
        orders:update { id = 1, status = "paid" }
        orders:rows():write()
    "#;
    let run = stored(&dir, program);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "{\"id\":1,\"name\":\"ann\",\"qty\":1,\"total\":100,\"status\":\"paid\"}\n"
    );
    let program = r#"
        local order = schema({ id = types.integer, name = types.text }, { key = "id" })
        store(DIR):table("orders", order)
    "#;
    let error = stored(&dir, program).stderr;
    assert!(
        error.contains("table: orders: the schema does not fit the rows stored: qty is dropped"),
        "{error}"
    );
}

#[test]
fn a_store_refuses_what_it_cannot_keep() {
    let dir = dir("store_refused");
    let cases = [
        ("store(DIR):table('t', schema { id = types.integer })", "a table's schema has a key"),
        (
            "local s = store(DIR); local k = schema({ id = types.integer }, { key = 'id' }); s:table('t', k); s:table('t', k)",
            "the table is declared already",
        ),
        ("store(DIR); store(DIR)", "is open in another process"),
        ("store(DIR, { sync = 'sometimes' })", "\"sync\" is \"commit\" or \"none\""),
        (
            "store(DIR):table('u', schema({ id = types.integer, name = types.text }, { key = 'id' })):get { 1, 2 }",
            "the key is 1 value(s), of id",
        ),
    ];
    for (program, expected) in cases {
        let run = stored(&dir, program);
        assert!(!run.success, "{program}");
        assert!(run.stderr.contains(expected), "{program}: {}", run.stderr);
    }
}

#[test]
fn a_failed_transaction_within_one_undoes_only_its_own_writes() {
    let dir = dir("store_nested");
    let program = format!(
        r#"{ORDER}
        local shop = store(DIR)
        local orders = shop:table("orders", order)
        shop:transaction(function()
          orders:insert {{ name = "kept" }}
          pcall(shop.transaction, shop, function()
            orders:insert {{ name = "undone" }}
            error("stop")
          end)
        end)
        orders:rows():select {{ "name" }}:write()
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "{\"name\":\"kept\"}\n");
}

#[test]
fn merge_changes_rows_with_a_key_and_adds_the_rest() {
    let dir = dir("merge_streams");
    file(&dir, "old.csv", "id,name,qty\n1,ann,2\n2,bob,5\n3,cy,1\n");
    let new = file(&dir, "new.csv", "id,qty\n2,9\n4,7\n4,8\n");
    let old = dir.join("old.csv").display().to_string();
    let merged = |options: &str| {
        let program = format!("merge(source '{new}', {{ key = 'id'{options} }})");
        let run = hawk(&["-o", "json", &program, &old], "");
        assert!(run.success, "{}", run.stderr);
        run.stdout
    };
    assert_eq!(
        merged(""),
        "{\"id\":1,\"name\":\"ann\",\"qty\":2}\n{\"id\":2,\"name\":\"bob\",\"qty\":9}\n\
         {\"id\":3,\"name\":\"cy\",\"qty\":1}\n{\"id\":4,\"qty\":8}\n"
    );
    assert_eq!(
        merged(", unmatched = false, matched = |o, n => { qty = o.qty + n.qty }|"),
        "{\"id\":1,\"name\":\"ann\",\"qty\":2}\n{\"id\":2,\"name\":\"bob\",\"qty\":14}\n\
         {\"id\":3,\"name\":\"cy\",\"qty\":1}\n"
    );
    assert_eq!(
        merged(", matched = false, unmatched = |n => { id = n.id, name = 'new' }|"),
        "{\"id\":1,\"name\":\"ann\",\"qty\":2}\n{\"id\":2,\"name\":\"bob\",\"qty\":5}\n\
         {\"id\":3,\"name\":\"cy\",\"qty\":1}\n{\"id\":4,\"name\":\"new\"}\n"
    );
    let error = failure(&[&format!("merge(source '{new}', {{}})"), &old], "");
    assert!(error.contains("merge: needs the key columns"), "{error}");
}

#[test]
fn each_runs_a_stream_now() {
    let program = "local n = 0 from({ { q = 2 }, { q = 3 } }):each(function(r) n = n + r.q end) print(n)";
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "5\n");
}

#[test]
fn a_store_table_merges_and_inserts_streams_of_rows() {
    let dir = dir("store_merge");
    let program = format!(
        r#"{ORDER}
        local orders = store(DIR):table("orders", order)
        print(orders:insert(from {{ {{ name = "ann" }}, {{ name = "bob", qty = 2 }} }}))
        print(orders:merge {{ {{ id = 2, qty = 5 }}, {{ id = 3, name = "cy" }} }})
        print(orders:merge({{ {{ id = 1, qty = 4 }}, {{ id = 7, name = "no" }} }}, {{
          matched = |old, new => {{ qty = old.qty + new.qty }}|, unmatched = false }}))
        print(orders:merge({{ {{ name = "cy", qty = 9 }}, {{ name = "dee" }} }}, {{ key = "name" }}))
        print(pcall(orders.merge, orders, {{ {{ id = 1, qty = 0 }} }}))
        orders:rows():select {{ "id", "name", "qty" }}:write()
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(lines[..4], ["2", "2", "1", "2"]);
    assert!(
        lines[4].starts_with("false\tthe rows do not fit the schema: qty: is below 1"),
        "{}",
        lines[4]
    );
    assert_eq!(
        lines[lines.len() - 4..],
        [
            "{\"id\":1,\"name\":\"ann\",\"qty\":5}",
            "{\"id\":2,\"name\":\"bob\",\"qty\":5}",
            "{\"id\":3,\"name\":\"cy\",\"qty\":9}",
            "{\"id\":4,\"name\":\"dee\",\"qty\":1}",
        ][..]
    );
}

#[test]
fn a_store_table_updates_and_deletes_the_rows_a_filter_passes() {
    let dir = dir("store_filtered");
    let program = format!(
        r#"{ORDER}
        local orders = store(DIR):table("orders", order)
        orders:insert {{ {{ name = "ann" }}, {{ name = "bob", qty = 3 }}, {{ name = "cy", qty = 5 }} }}
        print(orders:update(|qty > 2|, {{ qty = |qty + 1|, name = "big" }}))
        print(orders:update(|r => r.id == 1|, function(r) r.qty = 9 end))
        print((pcall(orders.update, orders, |qty > 0|, {{ qty = 0 }})))
        print(orders:delete(|qty == 6|), orders:delete(2), orders:delete(2))
        orders:rows():write()
        "#
    );
    let run = stored(&dir, &program);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "2\n1\nfalse\n1\ttrue\tfalse\n{\"id\":1,\"name\":\"ann\",\"qty\":9,\"total\":90}\n"
    );
}

#[test]
fn a_store_in_memory_writes_its_pages_under_the_temp_dir_and_removes_them() {
    let dir = dir("store_memory");
    let program = r#"
        local t = store():table("t", schema({ id = types.integer, name = types.text }, { key = "id" }))
        t:insert(from((function()
          local rows = {}
          for i = 1, 20000 do rows[i] = { id = i, name = string.rep("x", 40) } end
          return rows
        end)()))
        t:delete(|id % 2 == 0|)
        t:rows():select { n = count(), s = sum("id") }:write()
    "#;
    let temp = dir.display().to_string();
    let run = hawk(&["--memory", "1M", "--temp-dir", &temp, program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "{\"n\":10000,\"s\":100000000}\n");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

/// A filtered delete across many pages takes the rows it passes, is undone with a
/// transaction that fails, and is what the store holds when it is opened again.
#[test]
fn a_filtered_delete_across_pages_is_undone_and_kept() {
    let dir = dir("store_delete_pages");
    let program = r#"
        local shop = store(DIR)
        local t = shop:table("t", schema({ id = types.integer, name = types.text }, { key = "id" }))
        local rows = {}
        for i = 1, 20000 do rows[i] = { id = i, name = string.rep("x", i % 50) } end
        t:insert(rows)
        print(pcall(shop.transaction, shop, function()
          t:delete(|id % 3 == 0|)
          error("stop")
        end))
        print(t:delete(|id % 3 == 0 or id > 19990|))
        t:rows():select { n = count(), s = sum("id") }:write()
    "#;
    let run = stored(&dir, program);
    assert!(run.success, "{}", run.stderr);
    assert!(run.stdout.starts_with("false\t"), "{}", run.stdout);
    let (n, s) = (1..=20000)
        .filter(|i| !(i % 3 == 0 || *i > 19990))
        .fold((0, 0), |(n, s), i| (n + 1, s + i));
    let expected = format!("{{\"n\":{n},\"s\":{s}}}\n");
    assert!(
        run.stdout.ends_with(&format!("{}\n{expected}", 20000 - n)),
        "{}",
        run.stdout
    );
    let again = stored(
        &dir,
        r#"store(DIR):table("t", schema({ id = types.integer, name = types.text }, { key = "id" })):rows():select { n = count(), s = sum("id") }:write()"#,
    );
    assert_eq!(again.stdout, expected, "{}", again.stderr);
}

/// A filtered update across many pages that makes rows larger is undone with a
/// transaction that fails, and is what the store holds when it is opened again.
#[test]
fn a_filtered_update_across_pages_is_undone_and_kept() {
    let dir = dir("store_update_pages");
    let program = r#"
        local shop = store(DIR)
        local t = shop:table("t", schema({ id = types.integer, name = types.text }, { key = "id" }))
        local rows = {}
        for i = 1, 20000 do rows[i] = { id = i, name = "x" } end
        t:insert(rows)
        print(pcall(shop.transaction, shop, function()
          t:update(|id % 2 == 0|, { name = "gone" })
          error("stop")
        end))
        print(t:update(|id % 3 == 0|, { name = |string.rep("y", id % 200)| }))
        t:rows():select { n = count(), l = sum(|#name|) }:write()
    "#;
    let run = stored(&dir, program);
    assert!(run.success, "{}", run.stderr);
    assert!(run.stdout.starts_with("false\t"), "{}", run.stdout);
    let length: usize = (1..=20000).map(|i| if i % 3 == 0 { i % 200 } else { 1 }).sum();
    let expected = format!("{{\"n\":20000,\"l\":{length}}}\n");
    assert!(run.stdout.ends_with(&format!("6666\n{expected}")), "{}", run.stdout);
    let again = stored(
        &dir,
        r#"store(DIR):table("t", schema({ id = types.integer, name = types.text }, { key = "id" })):rows():select { n = count(), l = sum(|#name|) }:write()"#,
    );
    assert_eq!(again.stdout, expected, "{}", again.stderr);
}

/// A data file that rewrites have made over twice its live pages is written anew,
/// with the pages of a table the run did not declare, and the old file is removed.
#[test]
fn a_rewritten_store_is_written_to_a_new_data_file() {
    let dir = dir("store_fresh");
    let s = r#"local s = schema({ id = types.integer, name = types.text }, { key = "id" })"#;
    let first = format!(
        r#"{s}
        local shop = store(DIR)
        local rows = {{}}
        for i = 1, 20000 do rows[i] = {{ id = i, name = string.rep("a", 200) }} end
        shop:table("a", s):insert(rows)
        shop:table("b", s):insert {{ {{ id = 1, name = "kept" }}, {{ id = 2, name = "also" }} }}
        "#
    );
    assert!(stored(&dir, &first).success);
    for round in 0..4 {
        let program = format!(
            r#"{s}
            store(DIR):table("a", s):update(|id > 0|, {{ name = string.rep("{round}", 200) }})
            "#
        );
        let run = stored(&dir, &program);
        assert!(run.success, "{}", run.stderr);
    }
    let files: Vec<_> = fs::read_dir(dir.join("shop"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("data."))
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_ne!(files[0], "data.0");
    let last = format!(
        r#"{s}
        local shop = store(DIR)
        shop:table("a", s):rows():select {{ n = count(), l = sum(|#name|), f = first('name') }}:write()
        shop:table("b", s):rows():write()
        "#
    );
    let run = stored(&dir, &last);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        format!(
            "{{\"n\":20000,\"l\":4000000,\"f\":\"{}\"}}\n{{\"id\":1,\"name\":\"kept\"}}\n{{\"id\":2,\"name\":\"also\"}}\n",
            "3".repeat(200)
        )
    );
}

/// The files of a test of `-u`, in a directory of their own.
fn update_dir(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("hawk-update-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, text) in files {
        std::fs::write(dir.join(file), text).unwrap();
    }
    dir
}

/// `-u` rewrites each file with what the program gives for it alone.
#[test]
fn update_rewrites_each_file_with_its_own_rows() {
    let dir = update_dir(
        "each",
        &[("a.csv", "id,qty\n1,2\n2,0\n"), ("b.csv", "id,qty\n3,0\n4,7\n")],
    );
    let (a, b) = (dir.join("a.csv"), dir.join("b.csv"));
    let run = hawk(
        &[
            "-u",
            "where |qty > 0| { 'id', n = count() }",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
        ],
        "",
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "");
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "id,n\n1,1\n");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "id,n\n4,1\n");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A YAML file rewritten with `-u` keeps its comments.
#[test]
fn update_edits_yaml_in_place() {
    let text = "# web\nspec:\n  replicas: 2   # how many\n  image: web:1.0\n";
    let dir = update_dir("yaml", &[("deploy.yaml", text)]);
    let path = dir.join("deploy.yaml");
    let run = hawk(
        &[
            "-u",
            "update(function(r) r.spec.replicas = 5 end)",
            path.to_str().unwrap(),
        ],
        "",
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# web\nspec:\n  replicas: 5   # how many\n  image: web:1.0\n"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A run of `-u` that fails leaves its file as it was, with no temporary file beside it.
#[test]
fn update_that_fails_leaves_the_file() {
    let dir = update_dir("fails", &[("a.csv", "id,qty\n1,2\n")]);
    let path = dir.join("a.csv");
    let run = hawk(&["-u", "where |nope()|", path.to_str().unwrap()], "");
    assert!(!run.success);
    assert!(run.stderr.contains("a.csv"), "{}", run.stderr);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "id,qty\n1,2\n");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `-u` refuses what it cannot write back, and a program with no stream empties the file.
#[test]
fn update_refuses_what_it_cannot_write_back() {
    let dir = update_dir("refuses", &[("a.csv", "id\n1\n")]);
    let path = dir.join("a.csv");
    let path = path.to_str().unwrap();
    let run = hawk(&["-u", "-o", "json", ".", path], "");
    assert!(run.stderr.contains("cannot be used"), "{}", run.stderr);
    let run = hawk(&["-u", "."], "id\n1\n");
    assert!(run.stderr.contains("was given none"), "{}", run.stderr);
    let run = hawk(&["-u", "return input, input", path], "");
    assert!(!run.success);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "id\n1\n");
    let run = hawk(&["-u", "print(1)", path], "");
    assert_eq!((run.success, run.stdout.as_str()), (true, "1\n"), "{}", run.stderr);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A lambda whose body is assignments changes the row for `update` and `map`.
#[test]
fn a_lambda_of_assignments_changes_the_row() {
    let csv = "id,name,qty\n1,ann,2\n2,bo,5\n";
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "update(|qty = qty * 10; loud = string.upper(name)|)",
        ],
        csv,
    );
    assert_eq!(
        run.stdout, "id,name,qty,loud\n1,ann,20,ANN\n2,bo,50,BO\n",
        "{}",
        run.stderr
    );
    let run = hawk(&["-i", "csv", "-o", "csv", "map(|r => r.qty = r.qty + 1|)"], csv);
    assert_eq!(run.stdout, "id,name,qty\n1,ann,3\n2,bo,6\n", "{}", run.stderr);
    let run = hawk(
        &["-i", "json", "-o", "json", "update(|spec.replicas = 5;|)"],
        "{\"spec\":{\"replicas\":2}}\n",
    );
    assert_eq!(run.stdout, "{\"spec\":{\"replicas\":5}}\n", "{}", run.stderr);
    let run = hawk(
        &[
            "-i",
            "csv",
            "-o",
            "csv",
            "select { 'id', double = |r => r.qty * 2|, seven = |=> 7| }",
        ],
        csv,
    );
    assert_eq!(run.stdout, "id,double,seven\n1,4,7\n2,10,7\n", "{}", run.stderr);
}

/// A lambda of assignments gives no value, so a test refuses it.
#[test]
fn a_lambda_of_assignments_is_not_a_test() {
    let run = hawk(&["-i", "csv", "where |qty = 2|"], "qty\n2\n");
    assert!(!run.success);
    assert!(run.stderr.contains("`==` compares"), "{}", run.stderr);
}

/// `filter` is another name for `where`, on a stream, as a global and on an aggregate.
#[test]
fn filter_is_another_name_for_where() {
    let program = r#"
        local t = from { { id = 1, qty = 3 }, { id = 2, qty = 1 }, { id = 3, qty = 5 } }
        t:filter(|qty > 1|):select { n = count(), big = count():filter(|qty > 4|) }:write()
    "#;
    let run = hawk(&["-o", "json", program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "{\"n\":2,\"big\":1}\n");
    let run = hawk(&["-o", "json", "filter |qty > 1|"], "{\"qty\":1}\n{\"qty\":2}\n");
    assert_eq!(run.stdout, "{\"qty\":2}\n", "{}", run.stderr);
}

#[test]
fn a_store_written_by_concurrent_requests_keeps_every_row() {
    let program = r#"
        local s = schema({ id = types.integer { serial = true }, name = types.text }, { key = "id" })
        local orders = store("shop"):table("orders", s)
        local api = serve "http://127.0.0.1:0"
        api:post("/orders", function(req) return orders:insert { name = req.body } end)
    "#;
    let run = serving("store_concurrent", program, |address| {
        let clients: Vec<_> = (0..8)
            .map(|client| {
                let address = address.to_string();
                std::thread::spawn(move || {
                    for n in 0..25 {
                        let (status, _, _) = request(&address, "POST /orders HTTP/1.1", &format!("c{client}n{n}"));
                        assert_eq!(status, 200);
                    }
                })
            })
            .collect();
        clients.into_iter().for_each(|client| client.join().unwrap());
    });
    assert!(run.success, "{}", run.stderr);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("store_concurrent");
    let program = r#"
        local s = schema({ id = types.integer { serial = true }, name = types.text }, { key = "id" })
        store("shop"):table("orders", s):rows():select { n = count(), last = max("id") }:write()
    "#;
    let path = file(&dir, "count.lua", program);
    let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(["-f", &path])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "{\"n\":200,\"last\":200}\n");
}

#[test]
fn crud_answers_a_unique_index_broken_with_409() {
    let program = r#"
        local s = schema({ id = types.integer { serial = true }, email = types.text }, { key = "id", unique = "email" })
        local users = store("shop"):table("users", s)
        serve("http://127.0.0.1:0"):crud("/users", users)
    "#;
    let run = serving("crud_unique", program, |address| {
        let call = |method: &str, path: &str, body: &str| {
            let head = format!("{method} {path} HTTP/1.1\r\ncontent-type: application/json");
            let (status, _, body) = request(address, &head, body);
            (status, body)
        };
        assert_eq!(call("POST", "/users", r#"[{"email":"a@x"},{"email":"b@x"}]"#).0, 201);
        let taken = (
            409,
            "{\"code\":\"conflict\",\"message\":\"a row has this email\",\"details\":null,\"hint\":null}\n".to_string(),
        );
        assert_eq!(call("POST", "/users", r#"[{"email":"c@x"},{"email":"a@x"}]"#), taken);
        assert_eq!(call("PATCH", "/users/2", r#"{"email":"a@x"}"#), taken);
        assert_eq!(call("PUT", "/users/2", r#"{"email":"a@x"}"#), taken);
        assert_eq!(
            call("GET", "/users", "").1,
            "[{\"id\":1,\"email\":\"a@x\"},\n{\"id\":2,\"email\":\"b@x\"}]\n"
        );
    });
    assert!(run.success, "{}", run.stderr);
}

#[test]
fn crud_gives_the_rows_whose_fields_the_query_names() {
    let program = r#"
        local s = schema({
          id = types.integer { serial = true },
          customer = types.text,
          qty = types.number,
          note = types.optional(types.text),
        }, { key = "id", index = { "customer" } })
        local orders = store():table("orders", s)
        for i = 1, 3000 do orders:insert { customer = "c" .. (i % 300), qty = i % 7, note = (i % 2 == 0) and "x" or nil } end
        serve("http://127.0.0.1:0"):crud("/orders", orders)
    "#;
    let run = serving("crud_query", program, |address| {
        let get = |path: &str| {
            let (status, head, body) = request(address, &format!("GET {path} HTTP/1.1\r\nprefer: count=exact"), "");
            (status, head, body)
        };
        let (status, head, body) = get("/orders?customer=c7&limit=2");
        assert_eq!(status, 200, "{body}");
        assert!(head.contains("content-range: 0-1/10"), "{head}");
        assert_eq!(
            body,
            "[{\"id\":7,\"customer\":\"c7\",\"qty\":0,\"note\":null},\n{\"id\":307,\"customer\":\"c7\",\"qty\":6,\"note\":null}]\n"
        );
        // A number in the query is a number of the field's type, and an integer is equal
        // to a float of the same value.
        let (_, head, _) = get("/orders?customer=c7&qty=6.0");
        assert!(head.contains("content-range: 0-1/2"), "{head}");
        let (_, head, _) = get("/orders?note=x&qty=3");
        assert!(head.contains("/214"), "{head}");
        let (status, _, body) = get("/orders?qty=lots");
        assert_eq!(status, 400, "{body}");
        let (status, _, body) = get("/orders?colour=red");
        assert_eq!(status, 400);
        assert!(
            body.contains("a table's rows take limit, offset and their fields, not \\\"colour\\\""),
            "{body}"
        );
    });
    assert!(run.success, "{}", run.stderr);
}

#[test]
fn crud_serves_the_rows_of_a_table() {
    let program = r#"
        local s = schema({
          id = types.integer { serial = true },
          name = types.text,
          qty = types.integer { min = 1, default = 1 },
        }, { key = "id" })
        local orders = store("shop"):table("orders", s)
        serve("http://127.0.0.1:0"):crud("/orders", orders)
    "#;
    let run = serving("crud", program, |address| {
        let json = |method: &str, path: &str| format!("{method} {path} HTTP/1.1\r\ncontent-type: application/json");
        let call = |method: &str, path: &str, body: &str| {
            let (status, _, body) = request(address, &json(method, path), body);
            (status, body)
        };
        assert_eq!(
            call("POST", "/orders", r#"{"name":"ann"}"#),
            (201, "{\"id\":1,\"name\":\"ann\",\"qty\":1}\n".to_string())
        );
        assert_eq!(
            call("POST", "/orders", r#"[{"name":"bob","qty":2},{"name":"cy"}]"#).0,
            201
        );
        assert_eq!(
            call("POST", "/orders", r#"[{"id":9,"name":"x"},{"id":1,"name":"y"}]"#).0,
            409
        );
        assert_eq!(call("POST", "/orders", r#"{"name":"bad","qty":0}"#).0, 422);
        assert_eq!(
            call("GET", "/orders/2", ""),
            (200, "{\"id\":2,\"name\":\"bob\",\"qty\":2}\n".to_string())
        );
        assert_eq!(call("GET", "/orders/9", "").0, 404);
        assert_eq!(
            call("PATCH", "/orders/2", r#"{"qty":7}"#),
            (200, "{\"id\":2,\"name\":\"bob\",\"qty\":7}\n".to_string())
        );
        assert_eq!(call("PATCH", "/orders/9", r#"{"qty":7}"#).0, 404);
        assert_eq!(call("PUT", "/orders/10", r#"{"name":"put"}"#).0, 200);
        assert_eq!(call("PUT", "/orders/10", r#"{"id":11,"name":"put"}"#).0, 400);
        assert_eq!(call("DELETE", "/orders/3", "").0, 204);
        assert_eq!(call("DELETE", "/orders/3", "").0, 404);
        assert_eq!(
            call("GET", "/orders?offset=1&limit=2", ""),
            (
                200,
                "[{\"id\":2,\"name\":\"bob\",\"qty\":7},\n{\"id\":10,\"name\":\"put\",\"qty\":1}]\n".to_string()
            )
        );
    });
    assert!(run.success, "{}", run.stderr);
}

#[test]
fn crud_honours_prefer_etags_and_cors() {
    let program = r#"
        local s = schema({ id = types.integer { serial = true }, name = types.text }, { key = "id" })
        local orders = store("shop"):table("orders", s)
        serve("http://127.0.0.1:0", { cors = { "https://app.example" } }):crud("/orders", orders)
    "#;
    let run = serving("crud_prefer", program, |address| {
        let send = |head: &str, body: &str| request(address, head, body);
        let json = "content-type: application/json";
        let (status, _, _) = send(
            &format!("POST /orders HTTP/1.1\r\n{json}"),
            r#"[{"name":"a"},{"name":"b"},{"name":"c"}]"#,
        );
        assert_eq!(status, 201);

        let (status, headers, body) = send(
            &format!("POST /orders HTTP/1.1\r\n{json}\r\nprefer: return=headers-only"),
            r#"{"name":"d"}"#,
        );
        assert_eq!((status, body.as_str()), (201, ""));
        assert!(headers.contains("location: /orders/4"), "{headers}");
        assert!(headers.contains("preference-applied: return=headers-only"), "{headers}");

        let (status, _, body) = send(
            &format!("POST /orders HTTP/1.1\r\n{json}\r\nprefer: tx=rollback"),
            r#"{"id":9,"name":"x"}"#,
        );
        assert_eq!((status, body.as_str()), (201, "{\"id\":9,\"name\":\"x\"}\n"));
        assert_eq!(send("GET /orders/9 HTTP/1.1", "").0, 404);

        let (_, headers, body) = send("GET /orders?offset=1&limit=2 HTTP/1.1\r\nprefer: count=exact", "");
        assert!(headers.contains("content-range: 1-2/4"), "{headers}");
        assert_eq!(body.lines().count(), 2);
        let (_, headers, _) = send("GET /orders?offset=7 HTTP/1.1\r\nprefer: count=exact", "");
        assert!(headers.contains("content-range: */4"), "{headers}");

        let (_, headers, _) = send("GET /orders/1 HTTP/1.1", "");
        let tag = headers
            .lines()
            .find_map(|line| line.strip_prefix("etag: "))
            .unwrap()
            .to_string();
        let (status, _, body) = send(&format!("GET /orders/1 HTTP/1.1\r\nif-none-match: {tag}"), "");
        assert_eq!((status, body.as_str()), (304, ""));
        let patch =
            |tag: &str| format!("PATCH /orders/1 HTTP/1.1\r\n{json}\r\nif-match: {tag}\r\nprefer: return=minimal");
        assert_eq!(send(&patch("\"stale\""), r#"{"name":"z"}"#).0, 412);
        assert_eq!(send(&patch(&tag), r#"{"name":"z"}"#).0, 204);
        assert_eq!(send(&patch(&tag), r#"{"name":"y"}"#).0, 412);

        let (status, _, body) = send("DELETE /orders/2 HTTP/1.1\r\nprefer: return=representation", "");
        assert_eq!((status, body.as_str()), (200, "{\"id\":2,\"name\":\"b\"}\n"));

        let (status, headers, _) = send(
            "OPTIONS /orders/3 HTTP/1.1\r\norigin: https://app.example\r\naccess-control-request-method: DELETE",
            "",
        );
        assert_eq!(status, 204);
        assert!(
            headers.contains("access-control-allow-origin: https://app.example"),
            "{headers}"
        );
        assert!(
            headers.contains("access-control-allow-methods: get, put, patch, delete"),
            "{headers}"
        );
        let (_, headers, _) = send("GET /orders/3 HTTP/1.1\r\norigin: https://other.example", "");
        assert!(!headers.contains("access-control-allow-origin"), "{headers}");
    });
    assert!(run.success, "{}", run.stderr);
}

#[test]
fn openapi_describes_the_routes_and_schemas() {
    let program = r#"
        local s = schema({ id = types.integer, qty = types.integer { min = 1, default = 1 } }, { key = "id" })
        local orders = store("shop"):table("orders", s)
        serve("http://127.0.0.1:0")
          :crud("/orders", orders, { only = { "get" } })
          :get("/hello/{name}", function(req) return "hi" end)
          :openapi("/openapi.json", { title = "shop" })
    "#;
    let run = serving("openapi", program, |address| {
        let (status, _, body) = request(address, "GET /openapi.json HTTP/1.1", "");
        assert_eq!(status, 200);
        let document: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(document["info"]["title"], "shop");
        assert_eq!(
            document["components"]["schemas"]["orders"]["properties"]["qty"],
            serde_json::json!({ "type": "integer", "minimum": 1 })
        );
        assert_eq!(
            document["components"]["schemas"]["orders"]["required"],
            serde_json::json!(["id"])
        );
        let paths = document["paths"].as_object().unwrap();
        let mut names: Vec<&str> = paths.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(names, ["/hello/{name}", "/openapi.json", "/orders", "/orders/{id}"]);
        assert!(paths["/orders/{id}"].get("delete").is_none());
        assert_eq!(
            paths["/orders/{id}"]["get"]["parameters"][0]["schema"]["type"],
            "integer"
        );
    });
    assert!(run.success, "{}", run.stderr);
}

#[test]
fn a_filtered_update_takes_values_lambdas_functions_and_a_changing_function() {
    let program = r#"
        local s = schema({
          id = types.integer, qty = types.integer { min = 1 }, note = types.optional(types.text),
          total = types.integer { generated = |qty * 10| },
        }, { key = "id" })
        local t = store():table("t", s)
        t:insert { { id = 1, qty = 1 }, { id = 2, qty = 2 }, { id = 3, qty = 3 } }
        local bump = 5
        print(t:update(|qty >= 2|, { qty = |qty + bump|, note = "big" }))
        print(t:update(|id == 1|, { qty = function(r) return r.qty + r.id end }))
        print(t:update(|id == 3|, function(r) r.note = "three" end))
        print(t:update(|id == 2|, function(r) return { note = "two" } end))
        print(pcall(function() return t:update(|id == 2|, { colour = "red" }) end))
        print(pcall(function() return t:update(|id >= 2|, { qty = |qty - 10| }) end))
        t:rows():write()
    "#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(&lines[..4], ["2", "1", "1", "1"]);
    assert!(run
        .stdout
        .contains("false\tthe rows do not fit the schema: colour: is not in the schema"));
    assert!(run
        .stdout
        .contains("false\tthe rows do not fit the schema: qty: is below 1"));
    assert_eq!(
        &lines[lines.len() - 3..],
        [
            r#"{"id":1,"qty":2,"note":null,"total":20}"#,
            r#"{"id":2,"qty":7,"note":"two","total":70}"#,
            r#"{"id":3,"qty":8,"note":"three","total":80}"#,
        ]
    );
}

/// A stored table is read a page at a time, as columns, which give what Lua gives row
/// by row: with nulls, a field of integers and floats, row numbers and a `head`.
#[test]
fn a_stored_table_is_read_by_page_as_lua_reads_it() {
    let run = |test: &str| {
        let program = format!(
            r#"
            local s = schema({{ id = types.integer, qty = types.optional(types.integer),
                               mixed = types.optional(types.number), name = types.optional(types.text) }}, {{ key = "id" }})
            local t = store():table("t", s)
            local rows = {{}}
            for i = 1, 3000 do
              rows[i] = {{ id = i, qty = (i % 7 ~= 0) and i % 50 or nil,
                          mixed = (i % 3 == 0) and i / 4 or ((i % 5 ~= 0) and i or nil),
                          name = (i % 11 ~= 0) and ("n" .. i % 13) or nil }}
            end
            t:insert(rows)
            t:rows():where({test}):select {{ 'id', r = |at.row| }}:head(5):write()
            t:rows():where({test}):select {{ n = count(), q = sum('qty'), m = max('mixed'), l = min('name') }}:write()
            t:rows():select {{ 'name', n = count(), q = sum(|(qty or 0) * 2|) }}:sort {{ 'name' }}:write()
        "#
        );
        let run = hawk(&["-o", "json", &program], "");
        assert!(run.success, "{}", run.stderr);
        run.stdout
    };
    for (lambda, function) in [
        ("|qty > 20|", "function(r) return r.qty > 20 end"),
        (
            "|mixed and mixed > 100|",
            "function(r) return r.mixed and r.mixed > 100 end",
        ),
        (
            "|name == 'n3' or qty == nil|",
            "function(r) return r.name == 'n3' or r.qty == nil end",
        ),
        ("|id % 97 == 0|", "function(r) return r.id % 97 == 0 end"),
    ] {
        assert_eq!(run(lambda), run(function), "{lambda}");
    }
}

#[test]
fn a_constant_of_the_program_is_not_read_as_a_column_of_its_name() {
    let rows = "id,lo\n1,9\n5,9\n10,9\n";
    for (program, expected) in [
        ("local lo <const> = 5; return where(|id >= lo|)", "id,lo\n5,9\n10,9\n"),
        (
            "local lo <const> = 5; return where(|r => r.id >= lo and r.lo == 9|)",
            "id,lo\n5,9\n10,9\n",
        ),
        (
            "local lo <const> = 5; return select { x = |lo + id| }",
            "x\n6\n10\n15\n",
        ),
        ("local lo <const> = 5; return select { x = |id + 1| }", "x\n2\n6\n11\n"),
        // One name may be two constants, in two blocks of a function.
        (
            "local s = input
             do local lo <const> = 2; s = s:where(|id > lo|) end
             do local lo <const> = 9.5; s = s:where(|id < lo|) end
             return s",
            "id,lo\n5,9\n",
        ),
    ] {
        let run = hawk(&["--explain", "-i", "csv", "-o", "csv", program], rows);
        assert!(run.success, "{}", run.stderr);
        assert_eq!(run.stdout, expected, "{program}");
        assert!(!run.stderr.contains("runs in Lua"), "{program}: {}", run.stderr);
    }
}

/// A local that another function changes as the rows go by is read for each row, and one
/// that only the program changes has the value it holds when the stream runs.
#[test]
fn a_lambda_reads_a_local_as_it_is_for_each_row() {
    let rows = "id,lo\n1,9\n5,9\n10,9\n";
    for (program, expected) in [
        ("local lo = 5; return where(|id >= lo|)", "id,lo\n5,9\n10,9\n"),
        (
            "local lo = 5; return where(|r => r.id >= lo and r.lo == 9|)",
            "id,lo\n5,9\n10,9\n",
        ),
        (
            "local lo = 1; local s = where(|id >= lo|); lo = 6; return s",
            "id,lo\n10,9\n",
        ),
        ("local lo; return where(|id == lo|)", "id,lo\n"),
        ("local n = 0; return map(function(r) n = n + 4 end):where(|id > n|)", ""),
        (
            "local n = 12; return map(function(r) n = n - 4 end):where(|id > n|)",
            "id,lo\n5,9\n10,9\n",
        ),
        // The function that assigns `n` is made as the rows go by.
        (
            "local n = 12
             local function maker() return function() n = n - 4 end end
             return map(function(r) maker()() end):where(|id > n|)",
            "id,lo\n5,9\n10,9\n",
        ),
        // Only the coroutine whose local it is assigns `n`, and it is resumed as the rows
        // go by.
        (
            "local step = coroutine.wrap(function()
               local n = 12
               coroutine.yield(|id > n|)
               while true do n = n - 4; coroutine.yield() end
             end)
             local test = step()
             return map(function(r) step() end):where(test)",
            "id,lo\n5,9\n10,9\n",
        ),
        (
            "local t = from { { id = 1 }, { id = 5 }, { id = 10 } }
             for i = 1, 2 do t:where(|id == i * 5|):each(function(r) print(r.id) end) end",
            "5\n10\n",
        ),
    ] {
        let run = hawk(&["-i", "csv", "-o", "csv", program], rows);
        assert!(run.success, "{program}: {}", run.stderr);
        assert_eq!(run.stdout, expected, "{program}");
    }
}

#[test]
fn a_read_of_a_table_is_planned_with_the_values_of_locals() {
    let dir = dir("planned_locals");
    let program = format!(
        r#"
        local shop = store("{}/shop")
        local low = 3
        local t = shop:table("orders", schema({{
          id = types.integer, customer = types.text, lo = types.integer,
        }}, {{ key = "id", index = {{ "customer", {{ "lo", where = |lo > low| }} }} }}))
        local rows = {{}}
        for i = 1, 20000 do rows[i] = {{ id = i, customer = "c" .. i, lo = 0 }} end
        t:insert(rows)
        local function between(lo, hi) return t:rows():where |id >= lo and id < hi| end
        print(between(100, 103):explain())
        between(100, 103):each(function(r) print(r.id) end)
        local who = "c7"
        print(t:rows():where(|customer == who|):explain())
        local function count() who = "c8" end
        print(t:rows():where(|customer == who|):explain())
        local last = 19998
        print(t:delete(|id > last|))
        "#,
        dir.display()
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert!(lines[0].contains("id >= 100 and id < 103"), "{}", lines[0]);
    assert_eq!(lines[1..4], ["100", "101", "102"]);
    assert!(
        lines[4].contains("the index on customer: customer == \"c7\""),
        "{}",
        lines[4]
    );
    assert!(lines[5].contains("every row"), "{}", lines[5]);
    assert_eq!(lines[6], "2");
}

#[test]
fn ordering_a_scalar_with_nil_is_false_on_either_side() {
    let program = r#"
        for _, value in ipairs { date("2024-03-01"), decimal("1.5"), money("1 EUR") } do
          print(value < nil, value <= nil, value > nil, value >= nil)
          print(nil < value, nil <= value, nil > value, nil >= value)
        end"#;
    let run = hawk(&[program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "false\tfalse\tfalse\tfalse\n".repeat(6));
}

#[test]
fn a_read_of_a_table_is_planned_with_dates_held_by_locals() {
    let dir = dir("planned_dates");
    let program = format!(
        r#"
        local shop = store("{}/shop")
        local t = shop:table("events", schema({{
          at = types.timestamp, day = types.date, n = types.integer,
        }}, {{ key = "at", index = "day" }}))
        local start = timestamp("2024-01-01T00:00:00Z")
        local rows = {{}}
        for i = 0, 19999 do
          local at = start + hours(i)
          rows[i + 1] = {{ at = at, day = date(at), n = i }}
        end
        t:insert(rows)
        local from, to = start + hours(100), start + hours(103)
        local found = t:rows():where |at >= from and at < to|
        print(found:explain())
        found:each(function(r) print(r.n) end)
        local day = date("2024-02-01")
        print(t:rows():where(|day == day|):explain())
        print(t:rows():where(|r => r.day == day|):explain())
        t:rows():where(|r => r.day == day|):select({{ n = count() }}):each(function(r) print(r.n) end)
        print(t:delete(|at < from|))
        local late = shop:table("late", schema({{ id = types.integer, day = types.optional(types.date) }}, {{
          key = "id", index = {{ {{ "id", where = |r => r.day > day| }} }},
        }}))
        late:insert {{ {{ id = 1, day = day }}, {{ id = 2, day = day + days(1) }}, {{ id = 3 }} }}
        print(late:rows({{ index = "id" }}):where(|r => r.day > day and r.id >= 1|):explain())
        late:rows({{ index = "id" }}):where(|r => r.day > day and r.id >= 1|):each(function(r) print(r.id) end)
        "#,
        dir.display()
    );
    let run = hawk(&["--explain", &program], "");
    assert!(run.success, "{}", run.stderr);
    assert!(!run.stderr.contains("runs in Lua"), "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert!(
        lines[0].contains(
            r#"by its key: at >= timestamp("2024-01-05T04:00:00Z") and at < timestamp("2024-01-05T07:00:00Z")"#
        ),
        "{}",
        lines[0]
    );
    assert_eq!(lines[1..4], ["100", "101", "102"]);
    // A local hides the column of its name.
    assert!(lines[4].contains("every row"), "{}", lines[4]);
    assert!(
        lines[5].contains(r#"the index on day: day == date("2024-02-01")"#),
        "{}",
        lines[5]
    );
    assert_eq!(lines[6..8], ["24", "100"]);
    assert!(lines[8].contains("the index on id: id >= 1"), "{}", lines[8]);
    assert_eq!(lines[9..], ["2"]);
}

#[test]
fn calling_a_function_that_a_column_hides_says_so() {
    let rows = "date,n\n2024-03-01,1\n";
    let hint = "date is a column here, which hides the function date(); \
                name the row to call it, e.g. |r => date(r.date)|\n";
    for (program, place) in [
        ("where |date(date) > date('2024-01-01')|", "program:1: "),
        ("where \"date(n) == 1\"", "date(n) == 1:1: "),
        ("select { x = |date('2024-01-01')| }", "program:1: "),
        ("update |n = date('2024-01-01')|", "program:1: "),
    ] {
        let run = hawk(&["-i", "csv", program], rows);
        let said = &run.stderr;
        assert!(
            said.ends_with(&format!("runtime error: {place}{hint}")),
            "{program}: {said}"
        );
        assert_eq!(said.matches("runtime error").count(), 1, "{program}: {said}");
    }
    // These call a value that hides no function.
    for (program, message) in [
        ("where |n(1)|", "attempt to call a number value (global 'n')"),
        (
            "where |r => r.date(1)|",
            "attempt to call a string value (field 'date')",
        ),
        ("where |nope(1)|", "attempt to call a nil value (global 'nope')"),
    ] {
        let run = hawk(&["-i", "csv", program], rows);
        assert!(run.stderr.contains(message), "{program}: {}", run.stderr);
    }
}

#[test]
fn a_date_written_in_a_lambda_is_a_constant_unless_something_hides_its_type() {
    let dir = dir("written_dates");
    let store = format!(
        r#"
        local shop = store("{}/shop")
        local t = shop:table("days", schema({{ date = types.date, n = types.integer }}, {{ key = "date" }}))
        local u = shop:table("times", schema({{ day = types.date, n = types.integer }}, {{ key = "day" }}))
        "#,
        dir.display()
    );
    let fill = r#"
        local rows, others = {}, {}
        for i = 0, 9999 do
          local day = date("2000-01-01") + days(i)
          rows[i + 1], others[i + 1] = { date = day, n = i }, { day = day, n = i }
        end
        t:insert(rows); u:insert(others)"#;
    let run = hawk(&[&format!("{store}{fill}")], "");
    assert!(run.success, "{}", run.stderr);
    for (read, planned) in [
        (r#"u:rows():where |day < date("2000-01-03")|"#, true),
        (r#"u:rows():where |day < date "2000-01-03"|"#, true),
        (r#"u:rows():where 'day < date("2000-01-03")'"#, true),
        (r#"u:rows():where |day < date("2000-01-10") - days(7)|"#, true),
        (r#"t:rows():where |r => r.date < date("2000-01-03")|"#, true),
        (r#"t:rows():where |date < date("2000-01-03")|"#, false),
    ] {
        let run = hawk(&[&format!("{store} print({read}:explain())")], "");
        assert!(run.success, "{read}: {}", run.stderr);
        let by_key = run.stdout.contains(r#"< date("2000-01-03")"#);
        assert_eq!(by_key, planned, "{read}: {}", run.stdout);
        let run = hawk(&[&format!("{store} {read}:each(function(r) print(r.n) end)")], "");
        match planned {
            true => assert_eq!(run.stdout, "0\n1\n", "{read}: {}", run.stderr),
            false => assert!(run.stderr.contains("date is a column here"), "{read}: {}", run.stderr),
        }
    }
    // A program's own `date` is called.
    for own in [
        r#"date = function() return 5 end; return where |id >= date("2024-03-01")|"#,
        "days = function() return 5 end; return where |id >= days(7)|",
    ] {
        let run = hawk(&["-i", "csv", "-o", "csv", own], "id\n1\n5\n");
        assert_eq!(run.stdout, "id\n5\n", "{}", run.stderr);
    }
}

/// `--explain` names each lambda that Lua runs, once, and why, in the order the
/// stages are planned, from the last.
#[test]
fn explain_names_the_lambdas_that_lua_runs() {
    let program = "local lim, seen, limits = 1, 0, { a = 1 }\n\
                   local function count() seen = seen + 1 end\n\
                   return where(|a > lim|):where(|a > seen|):where(|a > limits.a|):select { x = |a % 2|, y = |tostring(a)|, z = |r => r.a .. r.s| }\
                   :where(|tostring(a) ~= nil|):where('x > 0')";
    let run = hawk(&["--explain", "-i", "csv", "-o", "json", program], "a,s\n1,p\n3,q\n");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "{\"x\":1,\"y\":\"3\",\"z\":\"3q\"}\n");
    assert_eq!(
        run.stderr,
        "hawk: explain: |tostring(a) ~= nil| runs in Lua, as hawk does not work out `tostring(a) ~= nil`\n\
         hawk: explain: |tostring(a)| runs in Lua, as hawk does not work out `tostring(a)`\n\
         hawk: explain: |a > limits.a| runs in Lua, as it reads `limits`, a local that holds a table; \
         copy the field it needs to a local\n\
         hawk: explain: |a > seen| runs in Lua, as it reads `seen`, a local that may change while the stream runs\n"
    );
    let quiet = hawk(&["-i", "csv", "-o", "json", program], "a,s\n1,p\n3,q\n");
    assert_eq!(quiet.stderr, "");
}

/// An update's lambdas that hawk works out itself change rows as the same functions
/// in Lua do, including a null, a decimal, and a row a lambda gives up on. A function
/// sees a null as `null`, where a lambda without parameters sees nil.
#[test]
fn an_update_works_out_lambdas_as_lua_does() {
    let changed = |lambdas: bool| {
        let changes = match lambdas {
            true => {
                "{ qty = |qty % 4 + 1|, name = |name and name:upper() or 'none'|, price = |price * 2|, \
                      ratio = |r => r.qty / 2| }"
            }
            false => {
                "{ qty = function(r) return r.qty % 4 + 1 end, \
                      name = function(r) return r.name ~= null and r.name:upper() or 'none' end, \
                      price = function(r) return r.price * 2 end, ratio = function(r) return r.qty / 2 end }"
            }
        };
        let program = format!(
            r#"
            local s = schema({{
              id = types.integer, qty = types.integer, name = types.optional(types.text),
              price = types.decimal, ratio = types.optional(types.number),
            }}, {{ key = "id" }})
            local t = store():table("t", s)
            t:insert {{
              {{ id = 1, qty = 7, name = "ann", price = 1.25 }},
              {{ id = 2, qty = -3, price = 123456789012345678.5 }},
              {{ id = 3, qty = 9, name = "Bo", price = 0.1 }},
            }}
            print(t:update(|id >= 2 or name == "ann"|, {changes}))
            t:rows():write()
        "#
        );
        let run = hawk(&[&program], "");
        assert!(run.success, "{}", run.stderr);
        run.stdout
    };
    let by_lambdas = changed(true);
    assert_eq!(by_lambdas, changed(false));
    assert!(by_lambdas.contains(r#"{"id":2,"qty":2,"name":"none""#), "{by_lambdas}");
}

#[test]
fn docs_and_console_serve_pages_for_the_servers_openapi_and_model() {
    let program = r#"
        serve("http://127.0.0.1:0")
          :model("/data", { people = from({ { name = "</script>" } }) })
          :openapi("/openapi.json")
          :docs("/docs", { title = "A <shop>" })
          :console("/console")
    "#;
    let run = serving("pages", program, |address| {
        let (status, headers, body) = request(address, "GET /docs HTTP/1.1", "");
        assert_eq!(status, 200);
        assert!(headers.contains("content-type: text/html"), "{headers}");
        assert!(body.contains("<title>A &lt;shop&gt;</title>"), "{body}");
        assert!(body.contains(r#""url":"/openapi.json""#), "{body}");
        assert!(body.contains(r#""telemetry":false"#), "{body}");
        let (_, _, body) = request(address, "GET /console HTTP/1.1", "");
        assert!(body.contains(r#"{"model":"/data","streams":["people"]}"#), "{body}");
        let (_, _, body) = request(address, "GET /openapi.json HTTP/1.1", "");
        let document: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(document["paths"].get("/docs").is_none());
        assert!(document["paths"].get("/console").is_none());
        assert_eq!(document["servers"][0]["url"], "http://hawk");
        assert_eq!(document["paths"]["/data"]["post"]["tags"][0], "model /data");
    });
    assert!(run.success, "{}", run.stderr);
    let run = hawk(&[r#"serve("http://127.0.0.1:0"):docs("/docs")"#], "");
    assert!(run.stderr.contains("call api:openapi(path) first"), "{}", run.stderr);
    let run = hawk(&[r#"serve("http://127.0.0.1:0"):console("/console")"#], "");
    assert!(run.stderr.contains("the server has no model"), "{}", run.stderr);
}

/// The `.log` segments in `directory`.
fn segments_in(directory: &Path) -> usize {
    fs::read_dir(directory)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|extension| extension == "log" || extension == "hlog")
        })
        .count()
}

#[test]
fn a_store_keeps_its_log_for_as_long_as_keep_says() {
    let directory = dir("keep");
    let shop = directory.join("shop");
    let program = |options: &str| {
        format!(
            r#"local shop = store("{}"{options})
            local t = shop:table("t", schema({{ id = types.integer, v = types.text }}, {{ key = "id" }}))
            for i = 1, 100 do
              shop:transaction(function() t:upsert({{ id = i, v = string.rep("x", 50) }}) end, {{ tag = "load" }})
            end
            shop:checkpoint()
            local n = 0
            t:rows():each(function() n = n + 1 end)
            print(n)"#,
            shop.display()
        )
    };
    let run = hawk(&[&program(r#", { keep = "1h", segment = "1KB" }"#)], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "100\n");
    assert!(segments_in(&shop.join("log")) > 2, "{}", segments_in(&shop.join("log")));
    let run = hawk(&[&program("")], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(segments_in(&shop.join("log")), 0);
}

#[test]
fn a_store_refuses_options_it_does_not_have() {
    for (options, message) in [
        ("{ keep = 5 }", r#"store: "keep" is a duration, e.g. "30d""#),
        (r#"{ keep = "a while" }"#, r#"store: "a while" is not a duration"#),
        (r#"{ segment = "big" }"#, r#"store: "big" is not a duration"#),
        (
            r#"{ clock = { ahead = 1 } }"#,
            r#"store: "clock" takes ahead = a duration"#,
        ),
        ("{ size = 1 }", r#"store: no option is called "size""#),
    ] {
        let run = hawk(&[&format!("store(nil, {options})")], "");
        assert!(!run.success);
        assert!(run.stderr.contains(message), "{options}: {}", run.stderr);
    }
}

#[test]
fn the_log_gives_each_commits_changes_with_the_rows_they_replaced() {
    let directory = dir("log_read");
    let program = format!(
        r#"local shop = store("{}", {{ keep = "1d" }})
        local orders = shop:table("orders", schema({{ id = types.integer, status = types.text }}, {{ key = "id" }}))
        local notes = shop:table("notes", schema({{ id = types.integer }}, {{ key = "id" }}))
        orders:insert {{ id = 1, status = "open" }}
        notes:insert {{ id = 9 }}
        shop:transaction(function()
          orders:update {{ id = 1, status = "paid" }}
          orders:update {{ id = 1, status = "closed" }}
          orders:insert {{ id = 2, status = "open" }}
          orders:delete(2)
        end, {{ tag = "close" }})
        orders:delete(1)
        shop:log {{ tables = {{ "orders" }} }}:select {{ "lsn", "tag", "op", "key", "before", "after" }}:write()
        shop:log {{ from = "2000-01-01T00:00:00Z", to = 3 }}:select {{ "lsn", "table" }}:write()"#,
        directory.join("shop").display()
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    let expected = [
        r#"{"lsn":1,"tag":null,"op":"schema","key":{},"before":null,"after":{"fields":[{"kind":"integer","name":"id"},{"kind":"text","name":"status"}],"key":["id"]}}"#,
        r#"{"lsn":3,"tag":null,"op":"insert","key":{"id":1},"before":null,"after":{"id":1,"status":"open"}}"#,
        r#"{"lsn":5,"tag":"close","op":"update","key":{"id":1},"before":{"id":1,"status":"open"},"after":{"id":1,"status":"closed"}}"#,
        r#"{"lsn":6,"tag":null,"op":"delete","key":{"id":1},"before":{"id":1,"status":"closed"},"after":null}"#,
        r#"{"lsn":1,"table":"orders"}"#,
        r#"{"lsn":2,"table":"notes"}"#,
        r#"{"lsn":3,"table":"orders"}"#,
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected, "{}", run.stdout);
    let program = format!(
        r#"local shop = store("{}", {{ keep = "1ms", segment = "1B" }})
        local notes = shop:table("notes", schema({{ id = types.integer }}, {{ key = "id" }}))
        notes:insert {{ id = 10 }}
        shop:checkpoint()
        shop:log {{ from = 1 }}:write()"#,
        directory.join("shop").display()
    );
    let run = hawk(&[&program], "");
    assert!(!run.success);
    assert!(
        run.stderr.contains("log: the log starts at LSN") || run.stderr.contains("log: the log holds no records"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_reader_resumes_where_it_stopped_and_on_commit_skips_its_own_commits() {
    let directory = dir("readers");
    let program = |phase: &str| {
        format!(
            r#"local shop = store("{}", {{ keep = "1d" }})
            local orders = shop:table("orders", schema({{ id = types.integer, status = types.text }}, {{ key = "id" }}))
            local audit = shop:table("audit", schema({{ lsn = types.integer, what = types.text }}, {{ key = "lsn" }}))
            shop:on_commit(function(tx)
              for change in tx:changes {{ table = "orders" }} do
                print("on_commit", change.op, change.key.id)
                audit:upsert {{ lsn = tx.lsn, what = change.op }}
              end
            end)
            shop:reader("archive"):follow(function(tx)
              for change in tx:changes() do
                print("archive", tx.tag or "", change.table, change.op)
              end
            end)
            if "{phase}" == "one" then
              orders:insert {{ id = 1, status = "open" }}
              shop:transaction(function() orders:update {{ id = 1, status = "closed" }} end, {{ tag = "close" }})
            else
              orders:delete(1)
            end"#,
            directory.join("shop").display()
        )
    };
    let run = hawk(&[&program("one")], "");
    assert!(run.success, "{}", run.stderr);
    let expected = [
        "archive\t\torders\tschema",
        "archive\t\taudit\tschema",
        "on_commit\tinsert\t1",
        "archive\t\torders\tinsert",
        "archive\t\taudit\tinsert",
        "on_commit\tupdate\t1",
        "archive\tclose\torders\tupdate",
        "archive\t\taudit\tinsert",
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected);
    let run = hawk(&[&program("two")], "");
    assert!(run.success, "{}", run.stderr);
    let expected = [
        "on_commit\tdelete\t1",
        "archive\t\torders\tdelete",
        "archive\t\taudit\tinsert",
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected);
}

#[test]
fn a_reader_of_a_store_that_does_not_keep_its_log_says_it_needs_one() {
    let directory = dir("reader_without_keep");
    let program = |follow: bool, id: i64| {
        format!(
            r#"local shop = store("{}")
            local t = shop:table("t", schema({{ id = types.integer }}, {{ key = "id" }}))
            if {follow} then shop:reader("r"):follow(function() end) end
            t:insert {{ id = {id} }}"#,
            directory.join("shop").display()
        )
    };
    assert!(hawk(&[&program(true, 1)], "").success);
    assert!(hawk(&[&program(false, 2)], "").success);
    let run = hawk(&[&program(true, 3)], "");
    assert!(!run.success);
    assert!(
        run.stderr.contains("follow: a reader needs a store that keeps its log"),
        "{}",
        run.stderr
    );
}

#[test]
fn at_gives_a_table_as_it_was_at_an_lsn_or_a_time() {
    let directory = dir("at");
    let program = format!(
        r#"local shop = store("{}", {{ keep = "1d", segment = "1KB" }})
        local t = shop:table("t", schema({{ id = types.integer, v = types.text }}, {{ key = "id" }}))
        for id = 1, 40 do t:insert {{ id = id, v = "a" }} end
        local before = shop:lsn()
        t:update {{ id = 2, v = "b" }}
        t:delete(3)
        t:insert {{ id = 41, v = "new" }}
        shop:transaction(function()
          t:delete(1)
          t:insert {{ id = 0, v = "first" }}
        end)
        t:delete(40)
        local function show(rows)
          local seen = {{}}
          rows:each(function(row) seen[#seen + 1] = row.id .. "=" .. row.v end)
          print(#seen, seen[1], seen[2], seen[3], seen[#seen])
        end
        show(t:at(before))
        show(t:at(before + 2))
        show(t:at(shop:lsn()))
        show(t:at("2000-01-01T00:00:00Z"))
        show(t:rows())"#,
        directory.join("shop").display()
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    let expected = [
        "40\t1=a\t2=a\t3=a\t40=a",
        "39\t1=a\t2=b\t4=a\t40=a",
        "39\t0=first\t2=b\t4=a\t41=new",
        "0\tnil\tnil\tnil\tnil",
        "39\t0=first\t2=b\t4=a\t41=new",
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected);
    let program = format!(
        r#"local shop = store("{}")
        local t = shop:table("t", schema({{ id = types.integer, v = types.text }}, {{ key = "id" }}))
        t:insert {{ id = 2, v = "b" }}
        t:update {{ id = 2, v = "c" }}
        t:at(shop:lsn() - 1):write()"#,
        directory.join("unkept").display()
    );
    let run = hawk(&[&program], "");
    assert!(!run.success);
    assert!(run.stderr.contains("at: t: the log holds no rows"), "{}", run.stderr);
}

#[test]
fn a_store_archives_its_closed_segments_and_logs_reads_them_back() {
    let directory = dir("archive");
    let backups = directory.join("backups");
    let program = format!(
        r#"local shop = store("{}", {{ keep = "0s", segment = "1KB", archive = archive.to("{}/{{yyyy}}") }})
        local t = shop:table("t", schema({{ id = types.integer, v = types.text }}, {{ key = "id" }}))
        for id = 1, 30 do t:insert {{ id = id, v = "a" }} end
        for id = 1, 10 do t:update {{ id = id, v = "b" }} end
        for id = 1, 5 do t:delete(id) end
        shop:archive()
        shop:checkpoint()
        local past = logs("{}/**")
        local n = 0
        past:at(31):table("t"):each(function() n = n + 1 end)
        print(n)
        past:history("t"):where(function(r) return r.id == 3 end):select {{ "id", "v" }}:write()
        past:log {{ from = 41, to = 42 }}:select {{ "lsn", "op", "key" }}:write()
        t:insert {{ id = 100, v = "live" }}
        logs("{}", shop):log {{ from = 46 }}:select {{ "lsn", "op", "key" }}:write()"#,
        directory.join("shop").display(),
        backups.display(),
        backups.display(),
        backups.display()
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    let expected = [
        "30",
        r#"{"id":3,"v":"a"}"#,
        r#"{"id":3,"v":"b"}"#,
        r#"{"lsn":41,"op":"update","key":{"id":10}}"#,
        r#"{"lsn":42,"op":"delete","key":{"id":1}}"#,
        r#"{"lsn":46,"op":"delete","key":{"id":5}}"#,
        r#"{"lsn":47,"op":"insert","key":{"id":100}}"#,
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected);
    assert_eq!(segments_in(&directory.join("shop").join("log")), 1);
    let year = fs::read_dir(&backups).unwrap().next().unwrap().unwrap().path();
    let mut archived: Vec<_> = fs::read_dir(&year)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    archived.sort();
    assert!(archived.len() > 40, "{}", archived.len());
    fs::remove_file(&archived[20]).unwrap();
    let program = format!(
        r#"local past = logs("{}")
        print(past:describe())
        past:log():write()"#,
        backups.display()
    );
    let run = hawk(&[&program], "");
    assert!(!run.success);
    assert!(run.stdout.contains("  gap   LSN 21 – 21"), "{}", run.stdout);
    assert!(
        run.stderr.contains("log: the segments lack LSN 21 – 21"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_segment_whose_archive_fails_stays_until_it_is_archived() {
    let directory = dir("archive_failing");
    let program = |fail: bool| {
        format!(
            r#"local copied = 0
            local shop = store("{}", {{ keep = "0s", segment = "1KB", archive = function(segment)
              if {fail} then error("the backup disk is full") end
              copied = copied + 1
            end }})
            local t = shop:table("t", schema({{ id = types.integer }}, {{ key = "id" }}))
            t:upsert {{ id = 1 }}
            t:upsert {{ id = 2 }}
            shop:checkpoint()
            print(copied)"#,
            directory.join("shop").display()
        )
    };
    let run = hawk(&[&program(true)], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stderr.matches("the backup disk is full").count(),
        1,
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("the log keeps the segment"), "{}", run.stderr);
    let kept = segments_in(&directory.join("shop").join("log"));
    assert!(kept > 1, "{kept}");
    let run = hawk(&[&program(false)], "");
    assert!(run.success, "{}", run.stderr);
    let copied: usize = run.stdout.trim().parse().unwrap();
    assert!(copied >= kept, "{copied} {kept}");
}

#[test]
fn archive_needs_keep_and_a_store_on_disk() {
    let run = hawk(&[r#"store("data", { archive = archive.to("/tmp") })"#], "");
    assert!(run.stderr.contains("store: archive needs keep"), "{}", run.stderr);
    let run = hawk(&[r#"store(nil, { keep = "1d", archive = archive.to("/tmp") })"#], "");
    assert!(
        run.stderr.contains("store: archive is for a store on disk"),
        "{}",
        run.stderr
    );
    let run = hawk(&[r#"store():reader(":archive")"#], "");
    assert!(
        run.stderr.contains("reader: a name that starts with \":\" is hawk's"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_schedule_runs_when_it_is_due_and_keeps_its_last_run_in_the_store() {
    let directory = dir("schedule");
    let program = |every: &str| {
        format!(
            r#"local shop = store("{}")
            shop:schedule("tidy", "{every}", function() print("tidied") end)
            print("done")"#,
            directory.join("shop").display()
        )
    };
    let run = hawk(&[&program("1d")], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "tidied\ndone\n");
    let run = hawk(&[&program("1d")], "");
    assert_eq!(run.stdout, "done\n");
    let run = hawk(&[&program("1ms")], "");
    assert!(
        run.stdout.starts_with("tidied\n") && run.stdout.ends_with("done\n"),
        "{}",
        run.stdout
    );
    let run = hawk(&[r#"store():schedule("x", "every day", function() end)"#], "");
    assert!(
        run.stderr.contains("schedule: \"every day\" is not a schedule"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_store_writes_bases_on_the_schedule_it_is_given() {
    let directory = dir("scheduled_bases");
    let bases = directory.join("bases");
    let program = format!(
        r#"local shop = store("{}", {{ bases = {{ every = "7d", to = "{}" }} }})
        local t = shop:table("t", schema({{ id = types.integer }}, {{ key = "id" }}))
        t:upsert {{ id = 1 }}"#,
        directory.join("shop").display(),
        bases.display()
    );
    assert!(hawk(&[&program], "").success);
    assert!(hawk(&[&program], "").success);
    let written: Vec<_> = fs::read_dir(&bases)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(written.len(), 1, "{written:?}");
    assert!(written[0].join("base.json").exists());
}

#[test]
fn logs_replays_from_a_base_once_the_segments_before_it_are_gone() {
    let directory = dir("bases_and_logs");
    let (backups, bases) = (directory.join("log"), directory.join("bases"));
    let program = format!(
        r#"local shop = store("{}", {{ keep = "0s", segment = "1KB", archive = archive.to("{}") }})
        local t = shop:table("t", schema({{ id = types.integer, v = types.text }}, {{ key = "id" }}))
        for id = 1, 10 do t:insert {{ id = id, v = "a" }} end
        print(shop:lsn())
        shop:base("{}")
        t:update {{ id = 2, v = "b" }}
        t:delete(10)
        shop:archive()
        shop:checkpoint()
        print(shop:lsn())"#,
        directory.join("shop").display(),
        backups.display(),
        bases.display()
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "11\n13\n");
    let past = format!(r#"logs {{ "{}", "{}" }}"#, backups.display(), bases.display());
    let program = format!(
        r#"local need = ({past}):needed {{ from = 12 }}
        print(#need.needed, #need.unneeded)
        for _, path in ipairs(need.unneeded) do os.remove(path) end
        local past = {past}
        print(past:describe():match("restorable[^\n]*") ~= nil)
        local n = 0
        past:at(13):table("t"):each(function(row) n = n + 1 end)
        print(n)
        past:at(12):table("t"):where(function(row) return row.id == 2 end):write()
        past:history("t"):where(function(row) return row.id == 2 end):select {{ "v" }}:write()"#
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    let expected = [
        "3\t11",
        "true",
        "9",
        r#"{"id":2,"v":"b"}"#,
        r#"{"v":"a"}"#,
        r#"{"v":"b"}"#,
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected);
}

#[test]
fn a_store_opens_read_only_while_another_process_writes_it() {
    let directory = dir("read_only");
    let shop = directory.join("shop");
    let reader = format!(
        r#"local s = store("{}", {{ read_only = true }})
        local t = s:table("t", schema({{ id = types.integer, v = types.text }}, {{ key = "id" }}))
        t:rows():each(function(row) print(row.id, row.v) end)
        print(pcall(function() t:upsert {{ id = 9, v = "x" }} end))"#,
        shop.display()
    );
    let reading = directory.join("reader.lua");
    fs::write(&reading, reader).unwrap();
    let program = format!(
        r#"local shop = store("{}")
        local t = shop:table("t", schema({{ id = types.integer, v = types.text }}, {{ key = "id" }}))
        for id = 1, 3 do t:insert {{ id = id, v = "a" }} end
        shop:checkpoint()
        t:insert {{ id = 4, v = "b" }}
        local child = io.popen([[{} -f {}]])
        io.write(child:read("a"))
        child:close()"#,
        shop.display(),
        env!("CARGO_BIN_EXE_hawk"),
        reading.display()
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    let lines: Vec<_> = run.stdout.lines().collect();
    assert_eq!(lines[..4], ["1\ta", "2\ta", "3\ta", "4\tb"]);
    assert!(
        lines[4].starts_with("false") && lines[4].contains("the store is open read-only"),
        "{}",
        run.stdout
    );
    let run = hawk(&[r#"store("nowhere", { read_only = true })"#], "");
    assert!(run.stderr.contains("nowhere holds no store"), "{}", run.stderr);
}

#[test]
fn archives_and_bases_go_to_an_object_store_and_logs_reads_them_from_it() {
    let directory = dir("object_store");
    let place = |name: &str| format!("file://{}/{{store}}/{name}", directory.join("bucket").display());
    let (backups, bases) = (place("log"), place("bases"));
    let program = format!(
        r#"local shop = store("{}", {{ keep = "0s", segment = "1KB", archive = archive.to("{backups}") }})
        local t = shop:table("t", schema({{ id = types.integer, v = types.text }}, {{ key = "id" }}))
        for id = 1, 10 do t:insert {{ id = id, v = "a" }} end
        print(shop:base("{bases}"):match("^file://") ~= nil)
        t:update {{ id = 2, v = "b" }}
        t:delete(10)
        shop:archive()
        shop:checkpoint()
        print(shop:lsn())"#,
        directory.join("shop").display(),
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "true\n13\n");
    let bucket = format!("file://{}", directory.join("bucket").display());
    let program = format!(
        r#"local need = logs("{bucket}"):needed {{ from = 12 }}
        print(#need.needed, #need.unneeded)
        for _, where in ipairs(need.unneeded) do archive.remove(where) end
        local past = logs("{bucket}")
        print(#past:needed({{ from = 12 }}).unneeded)
        past:at(12):table("t"):where(function(row) return row.id == 2 end):write()
        past:history("t"):where(function(row) return row.id == 2 end):select {{ "v" }}:write()"#
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    let expected = ["3\t11", "0", r#"{"id":2,"v":"b"}"#, r#"{"v":"a"}"#, r#"{"v":"b"}"#];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected);
    let run = hawk(&[r#"logs("gs://somewhere")"#], "");
    assert!(
        run.stderr.contains("hawk reaches s3:// and file:// urls, not gs://"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_schema_changes_in_place_when_stored_rows_fit_it_and_migrates_when_asked() {
    let directory = dir("schema_changes");
    let shop = directory.join("shop");
    let first = format!(
        r#"local shop = store("{}", {{ keep = "1d" }})
        local t = shop:table("t", schema({{ id = types.integer, qty = types.integer }}, {{ key = "id" }}))
        for id = 1, 3 do t:insert {{ id = id, qty = id * 10 }} end"#,
        shop.display()
    );
    let run = hawk(&[&first], "");
    assert!(run.success, "{}", run.stderr);
    let changed = |fields: &str, options: &str| {
        format!(
            r#"local shop = store("{}", {{ keep = "1d" }})
            local ok, t = pcall(function()
              return shop:table("t", schema({{ {fields} }}, {{ key = "id" }}), {options})
            end)
            if not ok then print((tostring(t):gsub("\n.*", ""))) return end
            t:rows():write()"#,
            shop.display()
        )
    };
    let lines = |run: Run| -> Vec<String> {
        assert!(run.success, "{}", run.stderr);
        run.stdout.lines().map(str::to_string).collect()
    };
    let added = changed(
        "note = types.optional(types.text), qty = types.integer { min = 10 }, id = types.integer",
        "{}",
    );
    assert_eq!(
        lines(hawk(&[&added], "")),
        [
            r#"{"id":1,"qty":10,"note":null}"#,
            r#"{"id":2,"qty":20,"note":null}"#,
            r#"{"id":3,"qty":30,"note":null}"#
        ]
    );
    let tightened = changed(
        "id = types.integer, qty = types.integer { min = 15 }, note = types.optional(types.text)",
        "{}",
    );
    let refused = lines(hawk(&[&tightened], ""));
    assert!(
        refused[0].contains("t: 1 stored rows do not fit the schema, where qty's min is 15"),
        "{refused:?}"
    );
    let retyped = "id = types.integer, qty = types.text, note = types.optional(types.text)";
    let refused = lines(hawk(&[&changed(retyped, "{}")], ""));
    assert!(
        refused[0].contains("qty changes from integer to text. Declare it with { migrate = true }"),
        "{refused:?}"
    );
    assert_eq!(
        lines(hawk(&[&changed(retyped, "{ migrate = true }")], "")),
        [
            r#"{"id":1,"qty":"10","note":null}"#,
            r#"{"id":2,"qty":"20","note":null}"#,
            r#"{"id":3,"qty":"30","note":null}"#
        ]
    );
    let read = format!(
        r#"local shop = store("{}", {{ keep = "1d" }})
        shop:log {{ tables = {{ "t" }} }}:where(|op ~= "insert"|):select {{ "lsn", "op", "before" }}:write()
        local past = logs({{}}, shop)
        past:at(4):table("t"):write()
        past:history("t"):where(|id == 1|):select {{ "qty", "note" }}:write()"#,
        shop.display()
    );
    assert_eq!(
        lines(hawk(&[&read], "")),
        [
            r#"{"lsn":1,"op":"schema","before":null}"#,
            r#"{"lsn":5,"op":"schema","before":{"fields":[{"kind":"integer","name":"id"},{"kind":"integer","name":"qty"}],"key":["id"]}}"#,
            r#"{"lsn":6,"op":"migrate","before":{"fields":[{"kind":"integer","name":"id"},{"kind":"integer","min":10.0,"name":"qty"},{"kind":"text","name":"note","optional":true}],"key":["id"]}}"#,
            r#"{"id":1,"qty":10,"note":null}"#,
            r#"{"id":2,"qty":20,"note":null}"#,
            r#"{"id":3,"qty":30,"note":null}"#,
            r#"{"qty":10,"note":null}"#,
            r#"{"qty":"10","note":null}"#,
        ]
    );
}

#[test]
fn a_table_version_reads_the_others_through_up_and_down_and_keeps_keys_unique() {
    let directory = dir("versions");
    let shop = directory.join("shop");
    let v1 = r#"local v1 = shop:table("people", schema({ id = types.integer, name = types.text, email = types.optional(types.text) }, { key = "id", unique = { "email" } }))"#;
    let first = format!(
        r#"local shop = store("{}")
        {v1}
        v1:insert {{ id = 1, name = "Ann Lee", email = "ann@x" }}
        v1:insert {{ id = 2, name = "Bob Ray" }}"#,
        shop.display()
    );
    let run = hawk(&[&first], "");
    assert!(run.success, "{}", run.stderr);
    let second = format!(
        r#"local shop = store("{}")
        {v1}
        local people = shop:table("people", schema({{ id = types.integer, first = types.text, last = types.text, email = types.optional(types.text) }}, {{ key = "id" }}), {{
          version = 2,
          up = function(r)
            local first, last = r.name:match("(%S+) (%S+)")
            return {{ id = r.id, first = first, last = last, email = r.email }}
          end,
          down = function(r) return {{ id = r.id, name = r.first .. " " .. r.last, email = r.email }} end,
        }})
        people:insert {{ id = 3, first = "Cy", last = "Dee", email = "cy@x" }}
        people:rows():write()
        v1:rows():select {{ "id", "name" }}:write()
        local _, taken = pcall(function() people:insert {{ id = 1, first = "X", last = "Y" }} end)
        print((tostring(taken):gsub("\n.*", "")))
        local _, unique = pcall(function() people:insert {{ id = 4, first = "X", last = "Y", email = "cy@x" }} end)
        print((tostring(unique):gsub("\n.*", "")))
        people:update {{ id = 1, last = "Smith" }}
        local n = 0
        v1:rows():where(|id == 1|):each(function() n = n + 1 end)
        print(v1:get(1).name, n)
        v1:delete(3)
        print(people:get(3))"#,
        shop.display()
    );
    let run = hawk(&[&second], "");
    assert!(run.success, "{}", run.stderr);
    // The streams are written as the program ends, after the rest.
    let expected = [
        "runtime error: people@2: a row has this key",
        "runtime error: people@2: a row has this email",
        "Ann Smith\t1",
        "nil",
        r#"{"id":1,"first":"Ann","last":"Smith","email":"ann@x"}"#,
        r#"{"id":2,"first":"Bob","last":"Ray","email":null}"#,
        r#"{"id":1,"name":"Ann Smith"}"#,
        r#"{"id":2,"name":"Bob Ray"}"#,
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected, "{}", run.stdout);
    let refused = format!(
        r#"local shop = store("{}")
        shop:table("people", schema({{ id = types.integer }}, {{ key = "id" }}), {{ version = 3 }})"#,
        shop.display()
    );
    let run = hawk(&[&refused], "");
    assert!(
        run.stderr.contains("people: version 3 needs version 2 declared first"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_unique_index_versions_share_holds_each_value_once_across_them() {
    let directory = dir("versions_unique");
    let shop = directory.join("shop");
    let program = |unique: &str, body: &str| {
        format!(
            r#"local shop = store("{}")
            local v1 = shop:table("people", schema({{ id = types.integer, email = types.text }}, {{ key = "id"{unique} }}))
            local v2 = shop:table("people", schema({{ id = types.integer, email = types.text, age = types.optional(types.integer) }}, {{ key = "id" }}), {{
              version = 2,
              up = function(r) return {{ id = r.id, email = r.email }} end,
              down = function(r) return {{ id = r.id, email = r.email }} end,
            }})
            local function try(f) local _, e = pcall(f); print((tostring(e):gsub("\n.*", ""))) end
            {body}"#,
            shop.display()
        )
    };
    let unique = r#", unique = { "email" }"#;
    let body = r#"v1:insert { id = 1, email = "ann@x" }
        v2:insert { id = 2, email = "bob@x" }
        try(function() v2:insert { id = 3, email = "ann@x" } end)
        try(function() v1:insert { id = 4, email = "bob@x" } end)
        try(function() v1:update { id = 1, email = "bob@x" } end)
        v2:upsert { id = 1, email = "ann@x", age = 30 }
        v1:insert { id = 5, email = "cy@x" }
        v1:rows():write()"#;
    let run = hawk(&[&program(unique, body)], "");
    assert!(run.success, "{}", run.stderr);
    let expected = [
        "runtime error: people@2: a row has this email",
        "runtime error: people: a row has this email",
        "runtime error: people: a row has this email",
        r#"{"id":1,"email":"ann@x"}"#,
        r#"{"id":2,"email":"bob@x"}"#,
        r#"{"id":5,"email":"cy@x"}"#,
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected, "{}", run.stdout);
    let other = directory.join("other");
    let loose = program(
        "",
        r#"v1:insert { id = 1, email = "ann@x" }
        v2:insert { id = 2, email = "ann@x" }"#,
    )
    .replace(&shop.display().to_string(), &other.display().to_string());
    let run = hawk(&[&loose], "");
    assert!(run.success, "{}", run.stderr);
    let declared = program(unique, "").replace(&shop.display().to_string(), &other.display().to_string());
    let run = hawk(&[&declared], "");
    assert!(
        run.stderr.contains(
            "people@2: the unique index on email is shared with people, which has a row with the same values"
        ),
        "{}",
        run.stderr
    );
}

#[test]
fn upgrading_a_version_moves_its_rows_into_the_next_and_every_stored_version_is_declared() {
    let directory = dir("versions_upgrade");
    let shop = directory.join("shop");
    let v1 = r#"local v1 = shop:table("people", schema({ id = types.integer, name = types.text }, { key = "id" }))"#;
    let v2 = r#"local people = shop:table("people", schema({ id = types.integer, first = types.text, last = types.text }, { key = "id" }), {
          version = 2,
          up = function(r)
            local first, last = r.name:match("(%S+) (%S+)")
            return { id = r.id, first = first, last = last }
          end,
          down = function(r) return { id = r.id, name = r.first .. " " .. r.last } end,
        })"#;
    let program = |body: &str| format!("local shop = store(\"{}\")\n{body}", shop.display());
    let first = program(&format!(
        r#"{v1}
        {v2}
        v1:insert {{ id = 1, name = "Ann Lee" }}
        v1:insert {{ id = 2, name = "Bob Ray" }}
        people:insert {{ id = 3, first = "Cy", last = "Dee" }}"#
    ));
    let run = hawk(&[&first], "");
    assert!(run.success, "{}", run.stderr);
    // A program that leaves a stored version out reads and writes none of its family.
    let partial = program(&format!(
        r#"{v1}
        local _, missing = pcall(function() return v1:get(1) end)
        print((tostring(missing):gsub("\n.*", "")))"#
    ));
    let run = hawk(&[&partial], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.stdout.trim(),
        "runtime error: people: the store holds version 2 of people, which the program does not declare"
    );
    let upgrade = program(&format!(
        r#"{v1}
        {v2}
        local before = shop:lsn()
        local _, higher = pcall(function() return people:upgrade() end)
        print((tostring(higher):gsub("\n.*", "")))
        print(v1:upgrade())
        local _, upgraded = pcall(function() return v1:get(1) end)
        print((tostring(upgraded):gsub("\n.*", "")))
        print(shop:upgrade("people"))
        shop:log {{ from = before + 1 }}:select {{ "table", "op", "key" }}:write()"#
    ));
    let run = hawk(&[&upgrade], "");
    assert!(run.success, "{}", run.stderr);
    let expected = [
        "runtime error: people@2: version 2 is not the lowest declared, 1, which upgrades first",
        "2",
        "runtime error: people: the version is upgraded into the next, which holds its rows",
        "0",
        r#"{"table":"people","op":"delete","key":{"id":1}}"#,
        r#"{"table":"people@2","op":"insert","key":{"id":1}}"#,
        r#"{"table":"people","op":"delete","key":{"id":2}}"#,
        r#"{"table":"people@2","op":"insert","key":{"id":2}}"#,
        r#"{"table":"people","op":"drop","key":{}}"#,
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected, "{}", run.stdout);
    // The next run declares version 2 alone, from the log and then from a checkpoint.
    let after = program(&format!(
        r#"{v2}
        people:rows():write()
        shop:checkpoint()"#
    ));
    let rows = [
        r#"{"id":1,"first":"Ann","last":"Lee"}"#,
        r#"{"id":2,"first":"Bob","last":"Ray"}"#,
        r#"{"id":3,"first":"Cy","last":"Dee"}"#,
    ];
    for _ in 0..2 {
        let run = hawk(&[&after], "");
        assert!(run.success, "{}", run.stderr);
        assert_eq!(run.stdout.lines().collect::<Vec<_>>(), rows, "{}", run.stdout);
    }
    let run = hawk(&[&program(&format!("{v1}\n{v2}"))], "");
    assert!(
        run.stderr.contains("people: version 1 is upgraded into version 2"),
        "{}",
        run.stderr
    );
}

#[test]
fn upgrading_a_family_upgrades_each_version_into_the_next_until_the_newest_is_left() {
    let directory = dir("versions_upgrade_all");
    let shop = directory.join("shop");
    let program = |up3: &str, body: &str| {
        format!(
            r#"local shop = store("{}")
            local v1 = shop:table("t", schema({{ id = types.integer, a = types.integer }}, {{ key = "id" }}))
            local v2 = shop:table("t", schema({{ id = types.integer, b = types.integer }}, {{ key = "id" }}), {{
              version = 2, up = function(r) return {{ id = r.id, b = r.a * 10 }} end,
            }})
            local v3 = shop:table("t", schema({{ id = types.integer, c = types.integer }}, {{ key = "id" }}), {{
              version = 3, up = function(r) {up3} return {{ id = r.id, c = r.b + 1 }} end,
            }})
            {body}"#,
            shop.display()
        )
    };
    let fill = r#"v1:insert { id = 1, a = 1 }
        v1:insert { id = 2, a = 2 }
        v2:insert { id = 3, b = 30 }
        v3:insert { id = 4, c = 40 }"#;
    // A step that fails leaves the steps before it committed.
    let failing = r#"if r.id == 3 then error("no") end"#;
    let run = hawk(
        &[&program(
            failing,
            &format!(
                r#"{fill}
                local ok, e = pcall(function() return shop:upgrade("t") end)
                print(ok, (tostring(e):gsub("\n.*", "")))"#
            ),
        )],
        "",
    );
    assert!(run.success, "{}", run.stderr);
    assert!(
        run.stdout
            .starts_with("false\truntime error: t: a row cannot be upgraded into t@3"),
        "{}",
        run.stdout
    );
    let run = hawk(&[&program("", "")], "");
    assert!(
        run.stderr.contains("t: version 1 is upgraded into version 2"),
        "{}",
        run.stderr
    );
    let after = |body: &str| {
        format!(
            r#"local shop = store("{}")
            local v2 = shop:table("t", schema({{ id = types.integer, b = types.integer }}, {{ key = "id" }}), {{ version = 2 }})
            local v3 = shop:table("t", schema({{ id = types.integer, c = types.integer }}, {{ key = "id" }}), {{
              version = 3, up = function(r) return {{ id = r.id, c = r.b + 1 }} end,
            }})
            {body}"#,
            shop.display()
        )
    };
    let run = hawk(
        &[&after(
            r#"local before = shop:lsn()
            print(shop:upgrade("t"))
            v3:rows():write()
            shop:log { from = before + 1 }:where(|op == "drop"|):select { "table" }:write()"#,
        )],
        "",
    );
    assert!(run.success, "{}", run.stderr);
    let expected = [
        "3",
        r#"{"id":1,"c":11}"#,
        r#"{"id":2,"c":21}"#,
        r#"{"id":3,"c":31}"#,
        r#"{"id":4,"c":40}"#,
        r#"{"table":"t@2"}"#,
    ];
    assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected, "{}", run.stdout);
}

#[test]
fn reference_rows_match_the_script_seeds_start_a_table_and_once_runs_once() {
    let directory = dir("reference_data");
    let program = |currencies: &str, phase: &str| {
        format!(
            r#"local shop = store("{}")
            local before = shop:lsn()
            local currencies = shop:table("currencies", schema({{ code = types.text, name = types.text }}, {{ key = "code" }}), {{ rows = {{ {currencies} }} }})
            local users = shop:table("users", schema({{ id = types.integer, name = types.text }}, {{ key = "id" }}), {{ seed = {{ {{ id = 1, name = "admin" }} }} }})
            if "{phase}" == "two" then users:update {{ id = 1, name = "root" }} end
            print(shop:once("rename", function() users:insert {{ id = 2, name = "{phase}" }} end))
            print(pcall(function() shop:once("broken", function() users:insert {{ id = 3, name = "x" }}; error("stop") end) end) == false, users:get(3))
            print(shop:lsn() - before)
            currencies:rows():select {{ "code" }}:write()
            users:rows():write()"#,
            directory.join("shop").display()
        )
    };
    let lines = |run: Run| -> Vec<String> {
        assert!(run.success, "{}", run.stderr);
        run.stdout.lines().map(str::to_string).collect()
    };
    let two = r#"{ code = "GBP", name = "Pound" }, { code = "USD", name = "Dollar" }"#;
    assert_eq!(
        lines(hawk(&[&program(two, "one")], "")),
        [
            "true",
            "true\tnil",
            "5",
            r#"{"code":"GBP"}"#,
            r#"{"code":"USD"}"#,
            r#"{"id":1,"name":"admin"}"#,
            r#"{"id":2,"name":"one"}"#
        ]
    );
    let edited = r#"{ code = "GBP", name = "Pound sterling" }, { code = "EUR", name = "Euro" }"#;
    assert_eq!(
        lines(hawk(&[&program(edited, "two")], "")),
        [
            "false",
            "true\tnil",
            "2",
            r#"{"code":"EUR"}"#,
            r#"{"code":"GBP"}"#,
            r#"{"id":1,"name":"root"}"#,
            r#"{"id":2,"name":"one"}"#
        ]
    );
    let unchanged = lines(hawk(&[&program(edited, "three")], ""));
    assert_eq!(unchanged[..3], ["false", "true\tnil", "0"]);
}

#[test]
fn a_view_is_a_named_stream_read_like_a_table_and_served_by_crud() {
    let program = r#"
        local shop = store("shop")
        local orders = shop:table("orders", schema({
          id = types.integer, customer = types.text, status = types.text,
        }, { key = "id", index = { "status" } }))
        orders:insert { { id = 1, customer = "ann", status = "open" }, { id = 2, customer = "bob", status = "paid" }, { id = 3, customer = "ann", status = "open" } }
        local open = shop:view("open_orders", function() return orders:rows():where(|status == "open"|) end)
        print(shop:view("open_orders") == open, tostring(open))
        print(open:rows():where(|customer == "ann"|):explain():match("the index on status") ~= nil)
        print(pcall(function() shop:view("orders", function() end) end))
        serve("http://127.0.0.1:0"):crud("/open", open)
    "#;
    let run = serving("views", program, |address| {
        let get = |path: &str| {
            let (status, _, body) = request(address, &format!("GET {path} HTTP/1.1"), "");
            (status, body)
        };
        assert_eq!(
            get("/open?limit=1&offset=1"),
            (
                200,
                "[{\"id\":3,\"customer\":\"ann\",\"status\":\"open\"}]\n".to_string()
            )
        );
        let (status, body) = get("/open?customer=ann");
        assert_eq!(status, 400, "{body}");
        assert!(
            body.contains("a view is filtered by its function, not by customer"),
            "{body}"
        );
        assert_eq!(request(address, "POST /open HTTP/1.1", "{}").0, 405);
    });
    let lines: Vec<_> = run.stdout.lines().collect();
    assert_eq!(lines[..2], ["true\tview open_orders", "true"]);
    assert!(
        lines[2].starts_with("false") && lines[2].contains("orders is a view or a table already"),
        "{}",
        run.stdout
    );
}

/// The text of a program that declares the tables of `kept()` in `shop`.
const DECLARED: &str = r#"
    shop:table("orders", schema({ id = types.integer, qty = types.integer }, { key = "id" }))
    shop:table("other", schema({ id = types.integer }, { key = "id" }))
"#;

/// A mirror in `name` of `dir` of the store at one of `urls`, which serves what it has at
/// `address`.
fn mirrored(dir: &Path, name: &str, urls: &[&str], address: &str, options: &str) -> (Running, String) {
    let urls: Vec<String> = urls.iter().map(|url| format!("\"hawk://{url}/shop\"")).collect();
    let program = format!(
        r#"
        shop = mirror({{ {} }}, "{name}", {{ name = "{name}"{options} }})
        {DECLARED}
        serve("hawk://{address}"):store("shop", shop)
        "#,
        urls.join(", ")
    );
    let running = Running::start(dir, &format!("{name}.lua"), &program);
    let line = running.line("serving hawk://");
    let address = line.rsplit("hawk://").next().unwrap().to_string();
    (running, address)
}

/// What `program` prints, given `shop` and `orders` at `address`.
fn asked(address: &str, program: &str) -> String {
    let run = hawk(
        &[&format!(
            "shop = connect('hawk://{address}/shop'); orders = shop:table('orders')\n{program}"
        )],
        "",
    );
    run.stdout + &run.stderr
}

/// Runs `program` at `address` until it prints `wanted`.
fn until(address: &str, program: &str, wanted: &str) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let printed = asked(address, program);
        if printed.trim() == wanted {
            return;
        }
        assert!(std::time::Instant::now() < end, "{program} still gives {printed}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

const COUNT: &str = "shop:run(function() return orders:rows():select { n = count() } end):write()";

#[test]
fn a_mirror_copies_a_store_and_keeps_up_with_it() {
    let dir = dir("mirror");
    let (primary, address) = kept(&dir, "data", "127.0.0.1:0", "");
    asked(&address, "for id = 1, 500 do orders:insert { id = id, qty = id } end");
    let (mirror, copy) = mirrored(&dir, "copy", &[&address], "127.0.0.1:0", "");
    until(&copy, COUNT, "{\"n\":500}");
    asked(
        &address,
        "orders:upsert { id = 500, qty = 1 } orders:delete(1) orders:insert { id = 501, qty = 7 }",
    );
    until(
        &copy,
        "print(orders:get(500).qty, orders:get(1), orders:get(501) and 1)",
        "1\tnil\t1",
    );
    assert_eq!(
        asked(&copy, "orders:upsert { id = 500, qty = 2 } print(orders:get(500).qty)"),
        "2\n"
    );
    let refused = asked(&copy, "shop:reader('x'):follow(print, { live = false })");
    assert!(refused.contains("follow the primary"), "{refused}");
    assert_eq!(
        asked(&copy, "local s = shop:status() print(s.role, s.term)"),
        "mirror\t1\n"
    );
    assert_eq!(asked(&address, "print(shop:status().role)"), "primary\n");
    // It finds the primary again, with what was written while it was away.
    primary.stop();
    assert_eq!(asked(&copy, COUNT), "{\"n\":500}\n");
    let (primary, _) = kept(&dir, "data", &address, "");
    asked(&address, "orders:insert { id = 502, qty = 1 }");
    until(&copy, COUNT, "{\"n\":501}");
    mirror.stop();
    asked(&address, "orders:insert { id = 503, qty = 1 }");
    let once = format!(
        "shop = mirror('hawk://{address}/shop', '{}', {{ name = 'copy', live = false }})
        local status = shop:status()
        print(status.role)
        shop:table('orders', schema({{ id = types.integer, qty = types.integer }}, {{ key = 'id' }})):rows():select {{ n = count() }}:write()",
        dir.join("copy").display()
    );
    assert_eq!(hawk(&[&once], "").stdout, "mirror\n{\"n\":502}\n");
    let opened = hawk(&[&format!("store '{}'", dir.join("copy").display())], "");
    assert!(
        opened.stderr.contains("is a mirror; open it with mirror()"),
        "{}",
        opened.stderr
    );
    drop(primary);
}

#[test]
fn a_commit_that_mirrors_do_not_confirm_is_undone() {
    let dir = dir("mirror_confirm");
    let options = ", mirrors = { confirm = 1, timeout = \"600ms\" }";
    let (_primary, address) = kept(&dir, "data", "127.0.0.1:0", options);
    let refused = asked(&address, "orders:insert { id = 1, qty = 1 }");
    assert!(
        refused.contains("needs 1 mirrors to confirm it, and 0 are connected"),
        "{refused}"
    );
    let (mirror, copy) = mirrored(&dir, "copy", &[&address], "127.0.0.1:0", "");
    until(
        &address,
        "print((pcall(orders.upsert, orders, { id = 1, qty = 1 })))",
        "true",
    );
    // A mirror that is stopped keeps its connection, and confirms nothing.
    let signal = |name: &str| {
        let pid = mirror.child.id().to_string();
        Command::new("kill").args([name, &pid]).status().unwrap();
    };
    signal("-STOP");
    let began = std::time::Instant::now();
    let undone = asked(&address, "orders:insert { id = 2, qty = 1 }");
    assert!(
        undone.contains("was not confirmed by 1 mirror in time, so it is undone"),
        "{undone}"
    );
    assert!(began.elapsed() >= std::time::Duration::from_millis(600));
    assert_eq!(asked(&address, "print(orders:get(2))"), "nil\n");
    signal("-CONT");
    until(
        &address,
        "print((pcall(orders.upsert, orders, { id = 3, qty = 1 })))",
        "true",
    );
    until(
        &copy,
        "print(orders:get(1) and 1, orders:get(2), orders:get(3) and 1)",
        "1\tnil\t1",
    );
}

/// Writes through the mirror of a primary kept with `options`, and reads each write back
/// from the mirror at once.
fn writes_through_a_mirror(name: &str, options: &str) {
    let dir = dir(name);
    let (_primary, address) = kept(&dir, "data", "127.0.0.1:0", options);
    let (_mirror, copy) = mirrored(&dir, "copy", &[&address], "127.0.0.1:0", "");
    until(&copy, COUNT, "{\"n\":0}");
    let program = r#"
        print(orders:insert { id = 1, qty = 1 }.qty, orders:get(1).qty)
        print(orders:delete(1), orders:get(1))
        print(shop:transaction(function(qty) orders:insert { id = 2, qty = qty } return orders:get(2).qty end, 5), orders:get(2).qty)
        print(shop:transaction(function() orders:delete(2) return 1 end), orders:get(2))
        local _, failed = pcall(function() return shop:run(function() orders:delete(2) end) end)
        print((tostring(failed):gsub("\nstack.*", "")))
        orders:insert { id = 3, qty = 3 }
        print((pcall(orders.insert, orders, { id = 3, qty = 4 })))
        print(shop:run(function() return orders:get(3).qty end))
        local later = shop:pipelined()
        local sent, reads = later:table("orders"), {}
        for id = 10, 59 do
            sent:insert { id = id, qty = id }
            reads[#reads + 1] = later:run(function(id) return orders:get(id).qty end, id)
            reads[#reads + 1] = sent:get(id)
        end
        local seen = 0
        for _, read in ipairs(reads) do
            if read:wait() then seen = seen + 1 end
        end
        print(seen)
    "#;
    let printed = asked(&copy, program);
    let lines: Vec<_> = printed.lines().collect();
    assert_eq!(lines[..4], ["1\t1", "true\tnil", "5\t5", "1\tnil"], "{printed}");
    assert!(
        lines[4].ends_with("run() only reads; write in transaction()"),
        "{printed}"
    );
    assert_eq!(lines[5..], ["false", "3", "100"], "{printed}");
    assert_eq!(asked(&address, COUNT), "{\"n\":51}\n");
}

#[test]
fn a_write_to_a_mirror_is_made_by_its_primary_and_read_from_the_mirror_at_once() {
    writes_through_a_mirror("mirror_write", "");
}

#[test]
fn a_write_to_a_mirror_waits_for_the_primary_to_confirm_it() {
    writes_through_a_mirror("mirror_write_confirm", ", mirrors = { confirm = 1 }");
}

#[test]
fn a_mirror_is_promoted_and_the_others_and_the_old_primary_follow_it() {
    let dir = dir("mirror_promote");
    let options = ", mirrors = { confirm = 1, timeout = \"2s\" }";
    let (mut primary, a) = kept(&dir, "a", "127.0.0.1:0", options);
    let (b_running, b) = mirrored(&dir, "b", &[&a], "127.0.0.1:0", options);
    let (c_running, c) = mirrored(&dir, "c", &[&a, &b], "127.0.0.1:0", options);
    until(&a, "print((pcall(orders.upsert, orders, { id = 1, qty = 1 })))", "true");
    asked(&a, "for id = 2, 50 do orders:upsert { id = id, qty = id } end");
    until(&b, COUNT, "{\"n\":50}");
    until(&c, COUNT, "{\"n\":50}");
    primary.child.kill().unwrap();
    primary.child.wait().unwrap();
    let unnamed = asked(&b, "shop:promote()");
    assert!(unnamed.contains("other mirrors, as others ="), "{unnamed}");
    let few = asked(&b, "shop:promote { others = { 'hawk://127.0.0.1:1/shop' } }");
    assert!(few.contains("2 mirrors have to answer"), "{few}");
    let promoted = asked(
        &b,
        &format!("print(shop:promote {{ others = {{ 'hawk://{c}/shop' }} }})"),
    );
    assert_eq!(promoted, "2\n");
    until(
        &b,
        "print((pcall(orders.upsert, orders, { id = 51, qty = 1 })))",
        "true",
    );
    until(&c, COUNT, "{\"n\":51}");
    assert_eq!(asked(&c, "print(shop:status().term)"), "2\n");
    // The old primary comes back as a mirror of the new one.
    let (_a_running, a) = mirrored(&dir, "a", &[&b, &c], &a, "");
    until(&a, COUNT, "{\"n\":51}");
    assert_eq!(asked(&a, "print(shop:status().role)"), "mirror\n");
    // One that was promoted stays the primary when its program starts again.
    b_running.stop();
    let (_b_running, b) = mirrored(&dir, "b", &[&a, &c], &b, options);
    assert_eq!(asked(&b, "print(shop:status().role)"), "primary\n");
    until(
        &b,
        "print((pcall(orders.upsert, orders, { id = 52, qty = 1 })))",
        "true",
    );
    until(&a, COUNT, "{\"n\":52}");
    until(&c, COUNT, "{\"n\":52}");
    drop(c_running);
}

/// The stores of the tests of transactions: `shop`, which decides, and `bank`.
const TWO_STORES: &str = r#"
    local row = schema({ id = types.integer, v = types.integer }, { key = "id" })
    shop, bank = store("shop"), store("bank")
    orders, paid = shop:table("orders", row), bank:table("paid", row)
    function held() return #bank:prepared(), paid:get(1) and paid:get(1).v, orders:get(1) and orders:get(1).v end
"#;

#[test]
fn a_prepared_transaction_is_committed_by_its_id_in_a_later_run() {
    let dir = dir("prepared");
    let program = |text: &str| {
        let path = file(&dir, "program.lua", &format!("{TWO_STORES}\n{text}"));
        let run = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .args(["-f", &path])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8(run.stdout).unwrap() + &String::from_utf8(run.stderr).unwrap()
    };
    let first = program(
        r#"
        print(bank:prepare("a", function(v) paid:insert { id = 1, v = v } return "done", paid:get(1).v end, 7))
        print(held())
        print(pcall(function() paid:upsert { id = 1, v = 8 } end))
        print(pcall(function() bank:prepare("b", function() error("no") end) end))
        print(bank:prepared()[1].id, bank:prepared()[1].changes)
        "#,
    );
    assert!(first.starts_with("done\t7\n1\tnil\tnil\n"), "{first}");
    assert!(
        first.contains("held by the transaction prepared as \"a\"")
            && first.contains("no\n")
            && first.ends_with("a\t1\n"),
        "{first}"
    );
    let second = program(r#"print(bank:commit("a"), bank:commit("a"), bank:rollback("a")) print(held())"#);
    assert_eq!(second, "true\tfalse\tfalse\n0\t7\tnil\n");
}

#[test]
fn a_transaction_of_two_stores_commits_in_both_or_in_neither() {
    let dir = dir("transactions");
    let program = |text: &str| {
        let path = file(&dir, "program.lua", &format!("{TWO_STORES}\n{text}"));
        let run = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .args(["-f", &path])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8(run.stdout).unwrap() + &String::from_utf8(run.stderr).unwrap()
    };
    let printed = program(
        r#"
        tm = transactions(shop, { bank = bank })
        local function both(v, after)
          return tm:run(function(tx)
            orders:upsert { id = 1, v = v }
            local seen = tx:with("bank", function(v) paid:upsert { id = 1, v = v } return paid:get(1).v end, v)
            if after then after(tx) end
            return seen
          end)
        end
        print(both(1), held())
        print(pcall(both, 2, function() error("stop") end))
        print(held())
        print(pcall(both, 3, function(tx) pcall(function() tx:with("bank", function() error("refused") end) end) end))
        print(held())
        print(pcall(both, 4, function(tx) tx:with("nobody", function() end) end))
        print(held())
        print(#tm:pending(), shop:reader("r"):lsn())
        shop:log():select { tables = join(table, " ") }
        "#,
    );
    let lines: Vec<&str> = printed.lines().collect();
    assert_eq!(lines[0], "1\t0\t1\t1", "{printed}");
    for (failed, held) in [("stop", "0\t1\t1"), ("refused", "0\t1\t1"), ("nobody", "0\t1\t1")] {
        assert!(printed.contains(failed), "{printed}");
        assert!(printed.matches(held).count() >= 3, "{printed}");
    }
    // The bank goes after it was told to prepare, first before the decision and then after.
    let lost = program(
        r#"
        local lost = {
          prepare = function(_, ...) return bank:prepare(...) end,
          commit = function() error("the bank is away") end,
          rollback = function() error("the bank is away") end,
          prepared = function() return {} end,
        }
        tm = transactions(shop, { bank = lost })
        print(pcall(function()
          tm:run(function(tx)
            orders:upsert { id = 1, v = 5 }
            tx:with("bank", function() paid:upsert { id = 1, v = 5 } end)
            error("stop")
          end)
        end))
        print(held())
        tm:run(function(tx)
          orders:upsert { id = 1, v = 6 }
          tx:with("bank", function() paid:upsert { id = 2, v = 6 } end)
        end)
        print(held())
        print(#tm:pending(), tm:pending()[1].participant)
        "#,
    );
    assert!(lost.contains("1\t1\t1\n"), "{lost}");
    assert!(lost.contains("2\t1\t6\n1\tbank\n"), "{lost}");
    assert!(lost.contains("has yet to commit"), "{lost}");
    let recovered = program(
        r#"
        tm = transactions(shop, { bank = bank })
        print(held())
        print(paid:get(2).v, #tm:pending())
        local again = tm:recover()
        print(again.committed, again.rolled_back, next(again.errors))
        "#,
    );
    assert_eq!(recovered, "0\t1\t6\n6\t0\n0\t0\tnil\n");
}

#[test]
fn a_transaction_takes_in_a_store_that_another_hawk_serves() {
    let dir = dir("transactions_remote");
    let bank = r#"
        bank = store("bank", { keep = "1h" })
        bank:table("paid", schema({ id = types.integer, v = types.integer }, { key = "id" }))
        serve("hawk://ADDRESS"):store("bank", bank)
    "#;
    let running = Running::start(&dir, "bank.lua", &bank.replace("ADDRESS", "127.0.0.1:0"));
    let line = running.line("serving hawk://");
    let address = line.rsplit("hawk://").next().unwrap().to_string();
    let shop = |text: &str| {
        let program = format!(
            r#"
            local shop = store("shop")
            local orders = shop:table("orders", schema({{ id = types.integer, v = types.integer }}, {{ key = "id" }}))
            bank = connect("hawk://{address}/bank")
            {text}
            "#
        );
        let path = file(&dir, "shop.lua", &program);
        let run = Command::new(env!("CARGO_BIN_EXE_hawk"))
            .args(["-f", &path])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8(run.stdout).unwrap() + &String::from_utf8(run.stderr).unwrap()
    };
    let printed = shop(
        r#"
        local tm = transactions(shop, { bank = bank })
        local amount = 5
        print(tm:run(function(tx)
          orders:insert { id = 1, v = amount }
          return tx:with("bank", function(id) return paid:insert({ id = id, v = amount }).v end, 1)
        end))
        print(bank:table("paid"):get(1).v, #bank:prepared())
        print(pcall(function() transactions(shop, { bank = bank:pipelined() }) end))
        print(pcall(function() bank:table(":transactions"):get("x") end))
        bank:prepare("other:1", "paid:insert { id = 9, v = 9 }")
        bank:prepare(string.rep("0", 32) .. "-1", "paid:insert { id = 8, v = 8 }")
        "#,
    );
    assert!(printed.starts_with("5\n5\t0\n"), "{printed}");
    assert!(
        printed.contains("is pipelined") && printed.contains("no table called"),
        "{printed}"
    );
    // The server is killed with transactions prepared, and has them when it is back.
    drop(running);
    let _running = Running::start(&dir, "bank.lua", &bank.replace("ADDRESS", &address));
    _running.line("serving hawk://");
    let printed = shop(
        r#"
        local tm = transactions(shop, { bank = bank })
        print(#bank:prepared(), bank:prepared()[2].id, bank:commit("other:1"), bank:rollback(bank:prepared()[1].id))
        print(bank:table("paid"):get(9).v, bank:table("paid"):get(8))
        "#,
    );
    assert_eq!(printed, "2\tother:1\ttrue\ttrue\n9\tnil\n", "{printed}");
}

/// Gives the field `n` of the last row of a stream.
const ONE: &str = "local function one(rows) local n rows:each(function(row) n = row.n end) return n end";

/// Runs `program` with `db` connected to the database that the environment variable `name`
/// gives the address of. None without it, as the tests of other databases then do nothing.
///
/// NOTE: the tests make and drop tables called `hawk_...` there. PostgreSQL has to be started
/// with `max_prepared_transactions`.
fn with_database(name: &str, dir: &Path, program: &str) -> Option<String> {
    let address = std::env::var(name).ok()?;
    let path = file(
        dir,
        "database.lua",
        &format!("{ONE}\nlocal db = connect('{address}')\n{program}"),
    );
    let run = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(["-f", &path])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Some(String::from_utf8(run.stdout).unwrap() + &String::from_utf8(run.stderr).unwrap())
}

#[test]
fn postgresql_values_are_read_and_sent_as_hawks() {
    let dir = dir("postgres_values");
    let printed = with_database(
        "HAWK_POSTGRES",
        &dir,
        r#"
        db:query([[select 1::int2 a, 2.50::numeric b, 'x' c, true d, null::int e, '{1,2}'::int[] f,
          '{"k": [1]}'::jsonb g, '2026-12-19'::date h, '2026-12-19 10:00+01'::timestamptz i, '\x0aff'::bytea j, 1e300::float8 k]])
          :write("read.json")
        db:query("select $1::int + 1 as n, $2 as t, $3::jsonb as o, $4::timestamptz as at, $5::int is null as none",
          41, "it's", { a = { 1 } }, timestamp("2026-12-19T10:00:00Z"), nil):write("sent.json")
        print(pcall(function() db:query("select nothing") end))
        print(one(db:query("select count(*) as n from generate_series(1, 20000)")))
        print(one(db:query("select * from generate_series(1, 20000) as g(n)"):where |n > 19998|:select { n = count() }))
        "#,
    );
    let Some(printed) = printed else { return };
    assert!(
        printed.contains("(42703)") && printed.ends_with("20000\n2\n"),
        "{printed}"
    );
    let written = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
    assert_eq!(
        written("read.json"),
        concat!(
            r#"{"a":1,"b":2.50,"c":"x","d":true,"e":null,"f":[1,2],"g":{"k":[1]},"h":"2026-12-19","#,
            r#""i":"2026-12-19T09:00:00Z","j":"0aff","k":1e+300}"#,
            "\n"
        )
    );
    assert_eq!(
        written("sent.json"),
        "{\"n\":42,\"t\":\"it's\",\"o\":{\"a\":[1]},\"at\":\"2026-12-19T10:00:00Z\",\"none\":true}\n"
    );
}

/// A value is the same from a statement with parameters, whose rows MySQL sends in another
/// form.
#[test]
fn mysql_values_are_read_and_sent_as_hawks() {
    let dir = dir("mysql_values");
    let printed = with_database(
        "HAWK_MYSQL",
        &dir,
        r#"
        db:execute("drop table if exists hawk_values")
        db:execute([[create table hawk_values (a int, b decimal(5,2), c varchar(9), e int, g json, h date,
          i timestamp(3) null, d datetime null, t time, j varbinary(4), k double, u bigint unsigned)]])
        print(db:execute("insert into hawk_values values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 18446744073709551615)",
          1, "2.50", "it's", nil, { k = { 1 } }, date("2026-12-19"), timestamp("2026-12-19T09:00:00.5Z"),
          "2026-12-19 08:00:00", "07:30:00", "ab", 1e300))
        db:query("select * from hawk_values"):write("text.json")
        db:query("select * from hawk_values where a = ?", 1):write("binary.json")
        db:execute("drop table hawk_values")
        "#,
    );
    let Some(printed) = printed else { return };
    assert_eq!(printed, "1\n");
    let written = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
    assert_eq!(
        written("text.json"),
        concat!(
            r#"{"a":1,"b":2.50,"c":"it's","e":null,"g":{"k":[1]},"h":"2026-12-19","i":"2026-12-19T09:00:00.5Z","#,
            r#""d":"2026-12-19T08:00:00","t":"07:30:00","j":"6162","k":1e+300,"u":18446744073709551615}"#,
            "\n"
        )
    );
    assert_eq!(written("binary.json"), written("text.json"));
}

/// Both databases take part in a transaction with a store, and neither keeps a part of one
/// that fails.
#[test]
fn other_databases_take_part_in_transactions() {
    for (name, first, second) in [("HAWK_POSTGRES", "$1", "$2"), ("HAWK_MYSQL", "?", "?")] {
        let dir = dir(&format!("participant_{name}"));
        let printed = with_database(
            name,
            &dir,
            &format!(
                r#"
                local shop = store("shop")
                local orders = shop:table("orders", schema({{ id = types.integer }}, {{ key = "id" }}))
                db:execute("drop table if exists hawk_paid")
                db:execute("create table hawk_paid (id int primary key, v int)")
                local function count() return one(db:query("select count(*) as n from hawk_paid")) end
                local function pay(id) return db:execute("insert into hawk_paid values ({first}, {second})", id, 1) end
                print("plain", db:transaction(function() return pay(1) end), pcall(db.transaction, db, function() pay(2) error("stop") end))
                print("rows", count())
                print("caught", pcall(function() db:transaction(function() pay(3) pcall(pay, 3) end) end))
                local tm = transactions(shop, {{ db = db }})
                print("both", tm:run(function(tx) orders:insert {{ id = 1 }} return tx:with("db", pay, 10) end))
                print("failed", pcall(function()
                  tm:run(function(tx) orders:insert {{ id = 2 }} tx:with("db", pay, 11) error("stop") end)
                end))
                print("rows", orders:get(2), one(db:query("select count(*) as n from hawk_paid where id >= 10")))
                db:prepare("hawk:1", pay, 20)
                print("prepared", #db:prepared(), db:commit("hawk:1"), db:commit("hawk:1"), db:rollback("hawk:1"), #db:prepared())
                db:prepare(string.rep("0", 32) .. "-x", pay, 21)
                print("left", #db:prepared())
                db:rollback(string.rep("0", 32) .. "-x")
                db:execute("drop table hawk_paid")
                "#
            ),
        );
        let Some(printed) = printed else { continue };
        for wanted in [
            "plain\t1\tfalse\t",
            "both\t1\n",
            "failed\tfalse\t",
            "rows\tnil\t1\n",
            "prepared\t1\ttrue\tfalse\tfalse\t0\n",
            "left\t1\n",
        ] {
            assert!(printed.contains(wanted), "{name}: no {wanted:?} in {printed}");
        }
        assert!(!printed.contains("hawk:"), "{name}: {printed}");
    }
}

/// A client of PostgreSQL's protocol, which sends messages as they are given.
struct Postgres {
    stream: std::net::TcpStream,
}

/// What a server answers up to its next `ReadyForQuery`: each row as `= ` and its values
/// with tabs between them, the names of columns as `: ` and them, and an error as `! ` and
/// its code. Other messages are their letters.
type Answers = Vec<String>;

impl Postgres {
    fn connect(address: &str, database: &str, password: &str) -> (Postgres, Answers) {
        let stream = std::net::TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(60)))
            .unwrap();
        let mut client = Postgres { stream };
        let start = format!("\0\x03\0\0user\0ann\0database\0{database}\0\0");
        client.send(&Postgres::framed(start.as_bytes()));
        client.message(b'p', format!("{password}\0").as_bytes());
        let answers = client.answers();
        (client, answers)
    }

    fn framed(body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 4).to_be_bytes(), body].concat()
    }

    fn send(&mut self, bytes: &[u8]) {
        use std::io::Write;
        self.stream.write_all(bytes).unwrap();
    }

    fn message(&mut self, letter: u8, body: &[u8]) {
        self.send(&[&[letter], &Postgres::framed(body)[..]].concat());
    }

    /// Parses, binds with text `parameters` and executes `sql` for up to `most` rows, or all
    /// with 0, without a `Sync`.
    fn extended(&mut self, sql: &str, parameters: &[&str], most: u32) {
        self.message(b'P', format!("\0{sql}\0\0\0").as_bytes());
        let mut bind = b"\0\0\0\0".to_vec();
        bind.extend((parameters.len() as u16).to_be_bytes());
        for parameter in parameters {
            bind.extend((parameter.len() as u32).to_be_bytes());
            bind.extend(parameter.as_bytes());
        }
        bind.extend([0, 0]);
        self.message(b'B', &bind);
        self.execute(most);
    }

    fn execute(&mut self, most: u32) {
        self.message(b'E', &[&[0], &most.to_be_bytes()[..]].concat());
    }

    fn query(&mut self, sql: &str) -> Answers {
        self.message(b'Q', format!("{sql}\0").as_bytes());
        self.answers()
    }

    fn answers(&mut self) -> Answers {
        use std::io::Read;
        let mut answers = Vec::new();
        loop {
            let mut head = [0; 5];
            if self.stream.read_exact(&mut head).is_err() {
                answers.push("closed".to_string());
                return answers;
            }
            let length = u32::from_be_bytes(head[1..].try_into().unwrap());
            let mut body = vec![0; length as usize - 4];
            self.stream.read_exact(&mut body).unwrap();
            let until_nul = |from: usize| {
                let end = body[from..].iter().position(|byte| *byte == 0).unwrap() + from;
                (String::from_utf8(body[from..end].to_vec()).unwrap(), end + 1)
            };
            let short = |at: usize| u16::from_be_bytes(body[at..at + 2].try_into().unwrap());
            match head[0] {
                b'Z' => return answers,
                b'T' => {
                    let mut at = 2;
                    let mut names = Vec::new();
                    for _ in 0..short(0) {
                        let (name, end) = until_nul(at);
                        names.push(name);
                        at = end + 18;
                    }
                    answers.push(format!(": {}", names.join("\t")));
                }
                b'D' => {
                    let mut at = 2;
                    let mut values = Vec::new();
                    for _ in 0..short(0) {
                        let length = i32::from_be_bytes(body[at..at + 4].try_into().unwrap());
                        at += 4;
                        let end = at + length.max(0) as usize;
                        values.push(match length {
                            -1 => "\\N".to_string(),
                            _ => String::from_utf8(body[at..end].to_vec()).unwrap(),
                        });
                        at = end;
                    }
                    answers.push(format!("= {}", values.join("\t")));
                }
                b'C' => answers.push(until_nul(0).0),
                b'E' => {
                    let mut at = 0;
                    while body[at] != 0 {
                        let (field, end) = until_nul(at + 1);
                        if body[at] == b'C' {
                            answers.push(format!("! {field}"));
                        }
                        at = end;
                    }
                }
                b'R' | b'S' | b'K' | b'N' => {}
                letter => answers.push((letter as char).to_string()),
            }
        }
    }
}

/// A server of the tables of `tests/sql/rows.sql`, and a client of it.
fn sql_server(test: &str) -> (Running, String, Postgres) {
    let (running, address, mut client) = sql_server_of(
        test,
        r#"
        local shop = store()
        shop:table("customers", schema({ id = types.integer, name = types.text, city = types.optional(types.text),
            joined = types.date }, { key = "id" }))
        shop:table("orders", schema({ id = types.integer, customer = types.integer, day = types.date,
            at = types.datetime, status = types.enum { "new", "paid", "sent" }, total = types.number,
            discount = types.optional(types.number), items = types.integer },
            { key = "id", index = { "customer", "status" } }))
        shop:table("stock", schema({ warehouse = types.integer, item = types.integer,
            qty = types.optional(types.integer), price = types.decimal }, { key = { "warehouse", "item" } }))
        "#,
    );
    add_rows(&mut client);
    (running, address, client)
}

/// A server of the store `shop` that `tables` makes, and a client of it.
fn sql_server_of(test: &str, tables: &str) -> (Running, String, Postgres) {
    let serve = r#"serve("postgres://127.0.0.1:0", { token = "secret" }):store("shop", shop, { timeout = "20s" })"#;
    let running = Running::start(&dir(test), "serve.lua", &format!("{tables}\n{serve}"));
    let line = running.line("serving postgres://");
    let address = line.rsplit("postgres://").next().unwrap().to_string();
    let (client, answers) = Postgres::connect(&address, "shop", "secret");
    assert!(answers.is_empty(), "{answers:?}");
    (running, address, client)
}

/// Adds the rows of `tests/sql/rows.sql`.
fn add_rows(client: &mut Postgres) {
    for insert in include_str!("sql/rows.sql").lines() {
        let answers = client.query(insert);
        assert!(answers[0].starts_with("INSERT 0 "), "{answers:?}");
    }
}

/// The answers of `tests/sql/answers.txt` are PostgreSQL 18.7's, over the same rows in tables
/// of its types, with text in the order of its bytes. `tests/sql/answers.py` writes them.
#[test]
fn sql_is_answered_as_postgresql_answers_it() {
    let (_running, _, mut client) = sql_server("sql_answers");
    postgresql_agrees(&mut client, &[]);
}

/// Column tables answer as tables of rows do. Their joins and their tests of subqueries run as
/// `joined::Joined`.
#[test]
fn sql_over_column_tables_is_answered_as_postgresql_answers_it() {
    let (_running, _, mut client) = sql_server_of(
        "sql_column_answers",
        r#"
        local shop = store()
        local columns = { engine = "columns" }
        shop:table("customers", schema { id = types.integer, name = types.text, city = types.optional(types.text),
            joined = types.date }, columns)
        shop:table("orders", schema { id = types.integer, customer = types.integer, day = types.date,
            at = types.datetime, status = types.enum { "new", "paid", "sent" }, total = types.number,
            discount = types.optional(types.number), items = types.integer }, columns)
        shop:table("stock", schema { warehouse = types.integer, item = types.integer,
            qty = types.optional(types.integer), price = types.decimal }, columns)
        "#,
    );
    add_rows(&mut client);
    // It reads a column that only a key decides, and column tables have no key.
    let keyed = "select c.name, count(o.id) from customers c left join orders o on o.customer = c.id group by c.id order by c.id";
    assert_eq!(client.query(keyed), ["! 42803"]);
    postgresql_agrees(&mut client, &[keyed]);
}

/// A join of a few rows to a large table looks its rows up, by its key, the first part of its
/// key or an index. Each query gives what it gives over column tables, which have neither.
#[test]
fn sql_joins_look_up_the_rows_of_a_large_table() {
    let (_running, _, mut client) = sql_server_of(
        "sql_lookups",
        r#"
        local shop = store()
        local person = { id = types.integer, city = types.integer, name = types.text }
        local order = { person = types.integer, number = types.integer, item = types.integer,
            price = types.optional(types.integer) }
        local columns = { engine = "columns" }
        local tables = {
            shop:table("people", schema(person, { key = "id" })),
            shop:table("orders", schema(order, { key = { "person", "number" }, index = { "item" } })),
            shop:table("people_whole", schema(person), columns),
            shop:table("orders_whole", schema(order), columns),
        }
        local people, orders = {}, {}
        shop:transaction(function()
            for id = 1, 5000 do
                local row = { id = id * 3 - 4000, city = id % 700, name = "p" .. id }
                tables[1]:insert(row)
                people[#people + 1] = row
                for number = 1, 4 do
                    local row = { person = row.id, number = number, item = (id * 7 + number) % 3000,
                        price = number > 1 and id % 50 or nil }
                    tables[2]:insert(row)
                    orders[#orders + 1] = row
                end
            end
            tables[3]:append(people)
            tables[4]:append(orders)
        end)
        "#,
    );
    let queries = [
        "select p.name, o.number, o.item from people p join orders o on o.person = p.id where p.id = 500",
        "select p.name, o.number, o.item from orders o join people p on o.person = p.id where p.city = 12",
        "select p.name, o.number from orders o join people p on p.id = o.person where o.item = 77",
        "select p.name, o.number from people p join orders o on p.id = o.person and o.number = 2 where p.city = 9",
        "select a.item, b.person, b.number from orders a join orders b on b.item = a.item where a.person = 2",
        "select a.item, b.number from orders a join orders b on b.person = a.person and b.number = a.number where a.item = 5",
        "select p.name, o.number from people p left join orders o on o.person = p.id and o.price > 20 where p.city = 40",
        "select p.name, o.number from orders o right join people p on o.person = p.id where p.city < 3",
        "select count(*), sum(o.price) from people p, orders o where p.id = o.person and p.city = 12 and o.price > 5",
        "select p.name, q.name from people p, orders o, orders r, people q where p.id = 2 and o.person = p.id and r.item = o.item and q.id = r.person",
        "select count(*) from people p join orders o on o.person = p.id where p.id = 1",
    ];
    for query in queries {
        let sorted = |mut answers: Vec<String>| {
            answers.sort();
            answers
        };
        let whole = query
            .replace("people ", "people_whole ")
            .replace("orders ", "orders_whole ");
        let (found, expected) = (sorted(client.query(query)), sorted(client.query(&whole)));
        assert!(
            expected.iter().any(|line| line.starts_with("= ")),
            "{query}: {expected:?}"
        );
        assert_eq!(found, expected, "{query}");
    }
}

/// Asks the queries of `tests/sql/answers.txt` but for those in `except`.
fn postgresql_agrees(client: &mut Postgres, except: &[&str]) {
    // Two numbers may differ in their last digits, as the parts of a sum may be added in
    // another order.
    let same = |a: &str, b: &str| {
        let (a, b): (Vec<_>, Vec<_>) = (a.split('\t').collect(), b.split('\t').collect());
        a.len() == b.len()
            && a.iter().zip(&b).all(|(a, b)| {
                let number = |text: &str| text.trim_start_matches("= ").parse::<f64>();
                a == b
                    || matches!((number(a), number(b)), (Ok(a), Ok(b)) if (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1e-3))
            })
    };
    let mut wrong = Vec::new();
    let mut count = 0;
    for query in include_str!("sql/answers.txt").split("\n> ").skip(1) {
        let mut lines = query.lines();
        let sql = lines.next().unwrap();
        if except.contains(&sql) {
            continue;
        }
        let expected: Vec<&str> = lines.collect();
        let mut answers = client.query(sql);
        answers.retain(|line| [": ", "= ", "! "].iter().any(|start| line.starts_with(start)));
        count += 1;
        if answers.len() != expected.len() || !answers.iter().zip(&expected).all(|(a, b)| same(a, b)) {
            wrong.push(format!("{sql}\n  expected {expected:?}\n  got      {answers:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(count > 100, "{count}");
}

#[test]
fn sql_writes_are_transactions() {
    let (_running, address, mut client) = sql_server("sql_writes");
    let counted = "select count(*) from customers";
    let row = |id: u32| format!("insert into customers values ({id}, 'a', null, '2024-01-01')");
    // Each is sent whole, so it is one transaction.
    for (sql, answers) in [
        (row(100), "INSERT 0 1"),
        (row(100), "! 23505"),
        (format!("{}; select 1 / 0", row(101)), "INSERT 0 1 | ! 22012"),
        (counted.to_string(), ": count | = 61 | SELECT 1"),
        (format!("begin; {}; commit", row(102)), "BEGIN | INSERT 0 1 | COMMIT"),
        (
            format!("begin; {}; rollback", row(103)),
            "BEGIN | INSERT 0 1 | ROLLBACK",
        ),
        (counted.to_string(), ": count | = 62 | SELECT 1"),
        (
            "update customers set city = 'Hull' where id = 102 returning id, city".to_string(),
            ": id\tcity | = 102\tHull | UPDATE 1",
        ),
        ("update customers set id = 1 where id = 102".to_string(), "! 0A000"),
        (format!("{} on conflict do nothing", row(102)), "INSERT 0 0"),
        (
            format!(
                "{}, (102, 'b', null, '2024-01-01') on conflict (id) do update set name = excluded.name",
                row(102)
            ),
            "! 21000",
        ),
        (
            format!(
                "{} on conflict (id) do update set name = customers.name || excluded.name returning name, city",
                row(102)
            ),
            ": name\tcity | = aa\tHull | INSERT 0 1",
        ),
        ("delete from customers where id >= 100".to_string(), "DELETE 2"),
        (
            "insert into orders (id, status) values (1000, 'lost')".to_string(),
            "! 23514",
        ),
        ("create table t (a int)".to_string(), "! 0A000"),
    ] {
        assert_eq!(client.query(&sql).join(" | "), answers, "{sql}");
    }
    // A block that spans round trips may read. Its writes are refused, and fail it.
    assert_eq!(client.query("begin"), ["BEGIN"]);
    assert_eq!(client.query(counted)[1], "= 60");
    assert_eq!(client.query(&row(104)), ["! 0A000"]);
    assert_eq!(client.query(counted), ["! 25P02"]);
    assert_eq!(client.query("commit"), ["ROLLBACK"]);
    // It may write where the rest of it comes with its end.
    assert_eq!(client.query("begin"), ["BEGIN"]);
    assert_eq!(client.query(&format!("{}; commit", row(105))), ["INSERT 0 1", "COMMIT"]);
    let (mut other, _) = Postgres::connect(&address, "shop", "secret");
    assert_eq!(other.query(counted)[1], "= 61");
}

/// A `get()` of a peer is answered while the program's thread is busy, and shows the writes
/// that the peer sent before it and none that it sent after.
#[test]
fn a_peer_gets_rows_while_the_program_is_busy() {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};
    let running = Running::start(
        &dir("peer_readers"),
        "serve.lua",
        r#"
        local shop = store()
        local t = shop:table("t", schema({ id = types.integer, n = types.integer }, { key = "id" }))
        t:insert { id = 1, n = 0 }
        local api = serve "http://127.0.0.1:0"
        api:get("/busy", function()
          local until_ = os.time() + 4
          while os.time() < until_ do end
          return "done"
        end)
        serve("hawk://127.0.0.1:0"):store("shop", shop)
        "#,
    );
    let http = running
        .line("serving http://")
        .rsplit("http://")
        .next()
        .unwrap()
        .to_string();
    let address = running
        .line("serving hawk://")
        .rsplit("hawk://")
        .next()
        .unwrap()
        .to_string();
    let peer = |program: &str| {
        let shop = format!("local shop_url = 'hawk://{address}/shop'; local shop = connect(shop_url); local t = shop:table('t')\n{program}");
        let run = hawk(&[&shop], "");
        assert!(run.success, "{}", run.stderr);
        run.stdout
    };
    let ordered = peer(
        r#"
        local later = shop:pipelined()
        local sent = later:table("t")
        for n = 1, 300 do
            local before, also = sent:get(1), sent:get(1)
            sent:update { id = 1, n = n }
            local after = sent:get(1)
            assert(before:wait().n == n - 1 and also:wait().n == n - 1, "a get shows a later write")
            assert(after:wait().n == n, "a get misses an earlier write")
            assert(t:get(1).n == n, "a get misses a write that was answered")
        end
        -- A program that writes, between reads of the same connection.
        local odd = "local r = t:get(1) if r.n % 2 == 1 then t:update { id = 1, n = r.n + 1 } end return t:get(1).n"
        local read = "return t:get(1).n"
        for n = 301, 400 do
            sent:update { id = 1, n = n }
            local before, made = later:run(read), later:transaction(odd .. " -- " .. n)
            local after, got = later:run(read), sent:get(1)
            local even = n + n % 2
            assert(before:wait() == n, "a program misses an earlier write")
            assert(made:wait() == even, "a program is run wrongly")
            assert(after:wait() == even and got:wait().n == even, "a later read misses a program's write")
        end
        t:update { id = 1, n = 300 }
        print(pcall(function() return shop:table("none"):get(1) end))
        print((pcall(function() return t:get("x") end)))
        "#,
    );
    assert!(ordered.contains("the store has no table called \"none\""), "{ordered}");
    assert!(ordered.ends_with("false\n"), "{ordered}");

    std::thread::sleep(Duration::from_millis(200));
    let mut busy = std::net::TcpStream::connect(&http).unwrap();
    write!(busy, "GET /busy HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let start = Instant::now();
    assert_eq!(
        peer("for _ = 1, 100 do assert(t:get(1).n == 300) end print(t:get(2))"),
        "nil\n"
    );
    let summed = peer("for _ = 1, 100 do shop:run([[t:rows():select { n = sum('n') }]]):write() end");
    assert_eq!(summed, "{\"n\":300}\n".repeat(100));
    // A program that is cancelled stops, and no other does.
    let stopped = peer(
        r#"
        local sent = shop:pipelined():run("while true do end")
        assert(connect(shop_url):run("return t:get(1).n") == 300)
        sent:cancel()
        print(pcall(function() sent:wait() end))
        "#,
    );
    assert!(stopped.contains("the request was cancelled"), "{stopped}");
    assert!(start.elapsed() < Duration::from_millis(2000), "{:?}", start.elapsed());
    let mut answer = String::new();
    busy.read_to_string(&mut answer).unwrap();
    assert!(answer.contains("done"), "{answer}");
}

/// Statements that only read are answered while the program's thread is busy, and show what
/// clients were told is written, whichever thread wrote it.
#[test]
fn sql_reads_do_not_wait_for_the_program() {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};
    let running = Running::start(
        &dir("sql_readers"),
        "serve.lua",
        r#"
        local shop = store()
        local t = shop:table("t", schema({ id = types.integer, n = types.integer }, { key = "id" }))
        t:insert { id = 1, n = 10 }
        local api = serve "http://127.0.0.1:0"
        api:get("/busy", function()
          local until_ = os.time() + 4
          while os.time() < until_ do end
          return "done"
        end)
        api:get("/add", function() t:insert { id = 2, n = 20 } return "done" end)
        serve("postgres://127.0.0.1:0", { token = "secret" }):store("shop", shop, { timeout = "1s" })
        "#,
    );
    let http = running
        .line("serving http://")
        .rsplit("http://")
        .next()
        .unwrap()
        .to_string();
    let sql = running
        .line("serving postgres://")
        .rsplit("postgres://")
        .next()
        .unwrap()
        .to_string();
    let request = |path: &str| {
        let mut stream = std::net::TcpStream::connect(&http).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n").unwrap();
        stream
    };
    let done = |mut stream: std::net::TcpStream| {
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(answer.contains("done"), "{answer}");
    };
    let total = "select sum(n) from t";
    let (mut client, mut other) = (connect_to(&sql), connect_to(&sql));
    assert_eq!(client.query(total)[1], "= 10");
    done(request("/add"));
    assert_eq!(client.query(total)[1], "= 30");
    for n in 3..40 {
        assert_eq!(client.query(&format!("insert into t values ({n}, 1)")), ["INSERT 0 1"]);
        assert_eq!(other.query(total)[1], format!("= {}", 30 + n - 2));
    }
    // The program's thread answers this, as the readers have no catalog.
    assert_eq!(
        client.query("select count(*) from pg_class where relname = 't'")[1],
        "= 1"
    );

    // Writes that no one reads after are published once the program has a quiet moment.
    for n in 40..43 {
        assert_eq!(client.query(&format!("insert into t values ({n}, 1)")), ["INSERT 0 1"]);
    }
    std::thread::sleep(Duration::from_millis(200));
    let busy = request("/busy");
    std::thread::sleep(Duration::from_millis(500));
    let start = Instant::now();
    // One that runs too long is stopped by itself.
    let long = std::thread::spawn({
        let mut client = connect_to(&sql);
        move || client.query("select count(*) from generate_series(1, 100000000000)")
    });
    while !long.is_finished() {
        assert_eq!(other.query(total)[1], "= 70");
    }
    assert_eq!(long.join().unwrap(), ["! 57014"]);
    assert!(start.elapsed() < Duration::from_millis(2500), "{:?}", start.elapsed());
    // A write waits for the program, and is then seen.
    assert_eq!(client.query("update t set n = 11 where id = 1"), ["UPDATE 1"]);
    assert!(start.elapsed() > Duration::from_millis(2000), "{:?}", start.elapsed());
    assert_eq!(other.query(total)[1], "= 71");
    done(busy);
}

fn connect_to(address: &str) -> Postgres {
    Postgres::connect(address, "shop", "secret").0
}

#[test]
fn the_extended_protocol_runs_batches_of_statements() {
    let (_running, _, mut client) = sql_server("sql_extended");
    let (parsed, bound) = ("1", "2");
    let read = "select id, name from customers where id > $1 and joined < $2 order by id";
    client.extended(read, &["10", "2024-01-16"], 3);
    client.execute(3);
    client.message(b'S', b"");
    // `s` is a portal with more rows.
    let names = |ids: std::ops::Range<u32>| ids.map(|id| format!("= {id}\tname {id}")).collect::<Vec<_>>();
    let mut expected = vec![parsed.to_string(), bound.to_string()];
    expected.extend(names(11..14));
    expected.push("s".to_string());
    expected.extend(names(14..15));
    expected.push("SELECT 1".to_string());
    assert_eq!(client.answers(), expected);

    // The statements up to a `Sync` are one transaction, and those after an error are passed
    // over.
    let insert = "insert into customers values ($1, $2, null, '2024-01-01')";
    client.extended(insert, &["200", "x"], 0);
    client.extended(insert, &["200", "y"], 0);
    client.extended(insert, &["201", "z"], 0);
    client.message(b'S', b"");
    assert_eq!(client.answers(), ["1", "2", "INSERT 0 1", "1", "2", "! 23505"]);
    assert_eq!(client.query("select count(*) from customers where id >= 200")[1], "= 0");

    client.extended("select $1::int + 1", &["x"], 0);
    client.message(b'S', b"");
    assert_eq!(client.answers(), ["1", "! 22P02"]);
}

#[test]
fn a_sql_server_admits_those_with_its_token_to_its_stores() {
    let (_running, address, _client) = sql_server("sql_token");
    assert_eq!(Postgres::connect(&address, "shop", "wrong").1, ["! 28P01", "closed"]);
    assert_eq!(Postgres::connect(&address, "bank", "secret").1, ["! 3D000", "closed"]);
    let error = failure(&["serve('postgres://0.0.0.0:0')"], "");
    assert!(error.contains("this machine"), "{error}");
    // hawk's own client of PostgreSQL is one as well.
    let run = hawk(
        &[&format!(
            "db = connect('postgres://ann:secret@{address}/shop')
            print(db:execute('delete from customers where id > $1', 58))
            db:query('select count(*) as n, max(joined) as day from customers'):write()"
        )],
        "",
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "2\n{\"n\":58,\"day\":\"2024-02-28\"}\n");
}

/// A hawk that serves the HTTP routes of `program`, and its address.
fn http_server(test: &str, program: &str) -> (Running, String) {
    let running = Running::start(&dir(test), "serve.lua", program);
    let line = running.line("serving http://");
    (running, line.rsplit("http://").next().unwrap().to_string())
}

#[test]
fn an_http_client_pulls_rows_in_and_sends_them() {
    let (_server, address) = http_server(
        "http_client",
        r#"
        local api = serve "http://127.0.0.1:0"
        api:get("/v1/orders", function(req)
          local page = req.query.page or 1
          local next = page < 3 and { link = ("</v1/orders?page=%d>; rel=\"next\""):format(page + 1) } or {}
          return response { headers = next, body = from { { id = page * 10, who = req.headers.authorization } } }
        end)
        api:get("/v1/seen", function(req) return { q = req.query.q, x = req.headers["x-key"], path = req.path } end)
        api:post("/v1/orders", function(req)
          return response { status = 201, headers = { ["x-type"] = req.headers["content-type"] },
            body = req:rows():select { n = count(), t = sum("qty") } }
        end)
        api:delete("/v1/orders/{id}", function(req) end)
        api:post("/v1/old", function() return response { status = 303, headers = { location = "seen?q=moved" } } end)
        "#,
    );
    let run = |program: &str| {
        let program = format!(
            "api = connect('http://{address}/v1/', {{ token = 'T', headers = {{ ['X-Key'] = 'k' }} }})\n{program}"
        );
        hawk(&[&program], "")
    };
    let good = run(r#"
        local page = api:get("orders")
        while page do
          page:rows():write("/dev/stdout", { format = "csv" })
          print(page.status, page.ok, page.headers["content-type"])
          page = page.links.next and api:get(page.links.next)
        end
        print(json.encode(json.decode(api:get("/seen", { query = { q = "a b&c" }, headers = { ["x-key"] = "mine" } }).body)))
        local function post(options)
          local res = api:post("orders", options)
          print(res.status, res.headers["x-type"], (res.body:gsub("%s", "")))
        end
        post { body = { { qty = 2 }, { qty = 3 } } }
        post { body = from { { qty = 4 } }, headers = { ["content-type"] = "text/csv" } }
        print(api:delete("orders/5").status)
        print(api:post("old", { body = "x" }).body)
        local missing = api:get("nothing")
        print(missing.status, missing.ok, pcall(missing.rows, missing))
        "#);
    assert!(good.success, "{}", good.stderr);
    for part in [
        "200\ttrue\tapplication/json",
        r#""path":"/v1/seen""#,
        r#""q":"a b&c""#,
        r#""x":"mine""#,
        "201\tapplication/json\t[{\"n\":2,\"t\":5}]",
        "201\ttext/csv\t[{\"n\":1,\"t\":4}]",
        "\n204\n",
        r#""q":"moved""#,
        "404\tfalse\tfalse",
        "404 Not Found",
    ] {
        assert!(good.stdout.contains(part), "{part}: {}", good.stdout);
    }
    assert_eq!(good.stdout.matches(",Bearer T\n").count(), 3, "{}", good.stdout);
    for (program, expected) in [
        ("api:get('http://127.0.0.1:1/x')", "connect() to it"),
        ("api:get('x', { boddy = 1 })", "not \"boddy\""),
        ("api:post('x', { body = 5 })", "a body is text, a table or a stream"),
        ("connect('http://ann:secret@h/')", "give a user, a token"),
        ("connect('http://127.0.0.1:1'):get('/')", "refused"),
    ] {
        let run = run(program);
        assert!(
            !run.success && run.stderr.contains(expected),
            "{program}: {}",
            run.stderr
        );
    }
}

/// A token is for the address it was given with, and not for where that redirects to.
#[test]
fn an_http_client_keeps_its_headers_from_other_origins() {
    let (_other, other) = http_server(
        "http_redirected",
        r#"serve("http://127.0.0.1:0"):get("/", function(req) return { a = req.headers.authorization or "none", k = req.headers["x-key"] or "none" } end)"#,
    );
    let (_server, address) = http_server(
        "http_redirects",
        &format!(
            r#"
            local api = serve("http://127.0.0.1:0")
            api:get("/away", function() return response {{ status = 302, headers = {{ location = "http://{other}/" }} }} end)
            api:get("/round", function() return response {{ status = 302, headers = {{ location = "/round" }} }} end)
            api:get("/slow", function() local t = os.clock(); while os.clock() - t < 1 do end end)
            "#
        ),
    );
    let program = format!(
        "api = connect('http://{address}', {{ token = 'T', headers = {{ ['x-key'] = 'k' }} }})
        print(api:get('/away').body)
        print(pcall(api.get, api, '/round'))
        print(pcall(api.get, api, '/slow', {{ timeout = '50ms' }}))"
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    assert!(run.stdout.contains(r#"{"a":"none","k":"none"}"#), "{}", run.stdout);
    assert!(run.stdout.contains("more than 10 redirects"), "{}", run.stdout);
    assert!(run.stdout.contains("no response in 50ms"), "{}", run.stdout);
}

#[test]
fn a_peers_function_reads_the_tables_in_columns() {
    let server = Running::start(
        &dir("peer_columns"),
        "serve.lua",
        r#"
        local shop = store()
        local events = shop:table("events", schema({ ts = types.integer, n = types.integer }, {}), { engine = "columns", order = "ts" })
        events:append { { ts = 1, n = 2 }, { ts = 2, n = 5 } }
        serve("hawk://127.0.0.1:0"):store("shop", shop)
        "#,
    );
    let line = server.line("serving hawk://");
    let address = line.rsplit("hawk://").next().unwrap();
    let program = format!(
        "shop = connect('hawk://{address}/shop')
        shop:transaction(function() events:append {{ {{ ts = 3, n = 1 }} }} end)
        shop:run(function() return events:rows():where(|ts > 1|):select {{ n = sum('n') }} end):write()"
    );
    let run = hawk(&[&program], "");
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "{\"n\":6}\n");
}

/// An address that nothing listens on, as the parts of a program have to name the one they
/// share.
fn free_address() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().to_string()
}

/// Runs the files `parts` in the folder of `test`, each with its name, and gives the run and
/// the folder.
fn run_parts(test: &str, args: &[&str], parts: &[(&str, &str)]) -> (Run, PathBuf) {
    let dir = dir(test);
    let paths: Vec<String> = parts.iter().map(|(name, text)| file(&dir, name, text)).collect();
    let mut command = Command::new(env!("CARGO_BIN_EXE_hawk"));
    paths.iter().for_each(|path| {
        command.args(["-f", path]);
    });
    let output = command
        .args(args)
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let run = Run {
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
        success: output.status.success(),
        code: output.status.code(),
    };
    (run, dir)
}

/// The declaration that the parts of the programs below share.
const SHOP: &str = r#"
    local least = 0
    local M = {}
    function M.stock(shop)
        return shop:table("stock", schema({
            id = types.integer,
            left = types.integer { check = { enough = |v => v >= least| } },
        }, { key = "id" }))
    end
    return M
"#;

#[test]
fn parts_share_a_store_and_a_listener_hears_the_commits_of_the_others() {
    let program = r#"
        -- A listener, a part that fills the store, and one with two copies that take from it.
        -- hawk::listen
        local shop = store("shop")
        local seen = 0
        shop:on_commit(function(tx)
            for change in tx:changes { table = "stock" } do seen = seen + 1 end
            if seen == 401 then print("seen " .. seen) end
        end)
        shop = nil
        collectgarbage()
        shared = "a global of one part"

        -- hawk::fill
        assert(shared == nil)
        local stock = require("shop").stock(store("shop"))
        stock:insert { id = 1, left = 400 }

        -- hawk::take
        workers(2)
        local shop = store("shop")
        local stock = require("shop").stock(shop)
        for _ = 1, 200 do
            shop:transaction(function()
                stock:update { id = 1, left = stock:get(1).left - 1 }
            end)
        end

        -- hawk::tell
        local stock = require("shop").stock(store("shop"))
        print(step .. " left " .. stock:get(1).left)
    "#;
    // `require()` looks beside the script, and the markers have no space before them.
    let program: String = program.lines().map(|line| format!("{}\n", line.trim_start())).collect();
    let dir = dir("parts_share");
    file(&dir, "shop.lua", SHOP);
    let path = file(&dir, "program.lua", &program);
    let elsewhere = dir.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(["-v", "step=end:", "-f", &path])
        .current_dir(&elsewhere)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{error}");
    let mut lines: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    assert_eq!(lines, ["end: left 0", "seen 401"], "{error}");
}

#[test]
fn parts_that_cannot_run_as_they_ask_are_errors() {
    let refused = |test: &str, args: &[&str], parts: &[(&str, &str)], why: &str| {
        let (run, _) = run_parts(&format!("parts_refused_{test}"), args, parts);
        assert!(!run.success, "{test}");
        assert!(run.stderr.contains(why), "{test}: {}", run.stderr);
    };
    let two = [("a.lua", "print(1)"), ("b.lua", "print(input:rows())")];
    refused(
        "files",
        &["orders.csv"],
        &two,
        "orders.csv: there are 2 parts, so none is given the input",
    );
    let reads = [("a.lua", "print(1)"), ("b.lua", "input:select { n = count() }:write()")];
    refused(
        "stdin",
        &[],
        &reads,
        "standard input cannot be read by a program of 2 parts",
    );
    let first = "local shop = store()\nworkers(2)";
    refused(
        "late",
        &[],
        &[("a.lua", first)],
        "workers: call it first in the part, before store()",
    );
    for (test, what, call) in [
        ("every", "every", "every('1s', function() end)"),
        ("listen", "on_commit", "store('memory:a'):on_commit(function() end)"),
        (
            "schedule",
            "schedule",
            "store('memory:a'):schedule('x', '1d', function() end)",
        ),
    ] {
        let why = format!("{what}: this part has workers(3), so it would run 3 times");
        refused(test, &[], &[("a.lua", &format!("workers(3)\n{call}"))], &why);
    }
    let file = [("a.lua", "workers(2)")];
    refused(
        "workers_files",
        &["orders.csv"],
        &file,
        "orders.csv: the part has 2 copies, so none",
    );
    refused(
        "update",
        &["-u", "orders.csv"],
        &two,
        "-u takes a program of one part, and this has 2",
    );
    let outside = "local a = 1\n-- hawk::api\nprint(a)\n";
    refused(
        "outside",
        &[],
        &[("a.lua", outside)],
        "a.lua:1: this comes before the first part, hawk::api",
    );
    // Line numbers are the file's, and the error says which part it is of.
    let fails = "-- hawk::one\nprint('one')\n-- hawk::two\nerror('no')\n-- hawk::three\nprint('three')\n";
    let (run, _) = run_parts("parts_refused_fails", &[], &[("a.lua", fails)]);
    assert!(!run.success);
    assert_eq!(run.stdout, "one\n");
    assert!(
        run.stderr.contains("the part two: ") && run.stderr.contains("a.lua:4: no"),
        "{}",
        run.stderr
    );
    let (run, _) = run_parts("parts_exit", &[], &[("a.lua", "exit(3)"), ("b.lua", "print('never')")]);
    assert_eq!((run.code, &*run.stdout), (Some(3), ""), "{}", run.stderr);
}

#[test]
fn parts_declare_a_table_the_same_or_the_second_is_refused() {
    let declares = |check: &str, kind: &str| {
        format!(
            "local least = 1\nstore('shop'):table('stock', schema({{ id = types.integer, \
             n = types.{kind} {{ check = {check} }} }}, {{ key = 'id' }}))"
        )
    };
    // The first still has the store as the second opens it, as it listens to it.
    let first = declares("|v => v > least|", "integer") + "\nstore('shop'):on_commit(function() end)";
    let run = |test: &str, second: &str| run_parts(test, &[], &[("one.lua", &first), ("two.lua", second)]).0;
    let same = run(
        "parts_same",
        &format!("\n\n-- The same.\n{}", declares("|w  =>  w > least|", "integer")),
    );
    assert!(same.success, "{}", same.stderr);
    let check = run("parts_check", &declares("|v => v > 1|", "integer"));
    assert!(
        !check.success && check.stderr.contains("the check on n differs between"),
        "{}",
        check.stderr
    );
    assert!(check.stderr.contains("two.lua"), "{}", check.stderr);
    let captured = run(
        "parts_captured",
        &declares("|v => v > least|", "integer").replace("least = 1", "least = 2"),
    );
    assert!(
        !captured.success && captured.stderr.contains("the check on n differs"),
        "{}",
        captured.stderr
    );
    let kind = run("parts_kind", &declares("|v => v > least|", "number"));
    assert!(!kind.success && kind.stderr.contains("the schema"), "{}", kind.stderr);
}

#[test]
fn the_parts_of_a_program_serve_one_address_and_its_copies_answer_at_once() {
    let address = free_address();
    let program = format!(
        r#"
-- hawk::api
workers(4)
local stock = require("shop").stock(store("memory:shop"))
local api = serve("http://{address}")
api:get("/stock/{{id}}", function(req) return stock:get(tonumber(req.params.id)) end)
api:post("/take", function()
    return store("memory:shop"):transaction(function()
        return stock:update {{ id = 1, left = stock:get(1).left - 1 }}
    end)
end)
-- Each waits until the others have come too, which only copies that run at once can do.
local met = store("memory:met"):table("met", schema({{ id = types.integer {{ serial = true }} }}, {{ key = "id" }}))
api:get("/meet", function()
    met:insert {{}}
    local until_ = os.time() + 10
    while not met:get(4) do
        if os.time() > until_ then error("the others never came") end
    end
    return {{ met = true }}
end)

-- hawk::admin
local stock = require("shop").stock(store("memory:shop"))
stock:insert {{ id = 1, left = 100 }}
serve("http://{address}")
    :post("/stock", function(req) return stock:insert(req.body) end)
    :openapi("/openapi.json")
"#
    );
    let dir = dir("parts_serve");
    file(&dir, "shop.lua", SHOP);
    let run = serving_in(&dir, &program, |_| {
        let at_once = |count: usize, head: &'static str| {
            let clients: Vec<_> = (0..count)
                .map(|_| {
                    let address = address.clone();
                    std::thread::spawn(move || request(&address, head, "").0)
                })
                .collect();
            clients
                .into_iter()
                .for_each(|client| assert_eq!(client.join().unwrap(), 200));
        };
        assert_eq!(request(&address, "GET /openapi.json HTTP/1.1", "").0, 200);
        at_once(4, "GET /meet HTTP/1.1");
        at_once(40, "POST /take HTTP/1.1");
        let (_, _, body) = request(&address, "GET /stock/1 HTTP/1.1", "");
        assert_eq!(body.trim(), r#"{"id":1,"left":60}"#);
        let (status, headers, _) = request(&address, "DELETE /stock HTTP/1.1", "");
        assert_eq!(status, 405);
        assert!(headers.contains("allow: post"), "{headers}");
        assert_eq!(request(&address, "GET /none HTTP/1.1", "").0, 404);
        let (_, _, document) = request(&address, "GET /openapi.json HTTP/1.1", "");
        let document: serde_json::Value = serde_json::from_str(&document).unwrap();
        let paths: Vec<&String> = document["paths"].as_object().unwrap().keys().collect();
        assert_eq!(paths, ["/meet", "/openapi.json", "/stock", "/stock/{id}", "/take"]);
    });
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stderr.matches("hawk: serving").count(), 1, "{}", run.stderr);
    let twice = format!("serve('http://{address}'):get('/a/{{x}}', function() end)");
    let (run, _) = run_parts(
        "parts_route",
        &[],
        &[("a.lua", &twice), ("b.lua", &twice.replace("{x}", "{y}"))],
    );
    assert!(!run.success, "{}", run.stderr);
    assert!(
        run.stderr.contains("has a route for GET /a/{y} already"),
        "{}",
        run.stderr
    );
}

#[test]
fn two_parts_that_wait_for_each_others_stores_fail_one_and_the_other_commits() {
    let address = free_address();
    let part = |name: &str, first: &str, second: &str| {
        format!(
            r#"
-- hawk::{name}
local s = schema({{ id = types.integer {{ serial = true }} }}, {{ key = "id" }})
local first, second = store("memory:{first}"), store("memory:{second}")
local a, b = first:table("t", s), second:table("t", s)
local flags = store("memory:flags"):table("flags", schema({{ name = types.text }}, {{ key = "name" }}))
serve("http://{address}"):post("/{name}", function()
    local done, why = pcall(first.transaction, first, function()
        a:insert {{}}
        flags:insert {{ name = "{name}" }}
        while not (flags:get("one") and flags:get("two")) do end
        b:insert {{}}
    end)
    return {{ done = done, why = tostring(why) }}
end)
"#
        )
    };
    let count = format!(
        r#"
-- hawk::count
local s = schema({{ id = types.integer {{ serial = true }} }}, {{ key = "id" }})
local a, b = store("memory:a"):table("t", s), store("memory:b"):table("t", s)
local api = serve("http://{address}")
api:get("/a", function() return a:rows():select {{ n = count() }} end)
api:get("/b", function() return b:rows():select {{ n = count() }} end)
"#
    );
    let program = part("one", "a", "b") + &part("two", "b", "a") + &count;
    let run = serving("parts_deadlock", &program, |_| {
        let count = |name: &str| request(&address, &format!("GET /{name} HTTP/1.1"), "").2;
        // It is answered once every part is up, so that none has yet to open a store.
        assert_eq!(count("a").trim(), r#"[{"n":0}]"#);
        let asks = ["one", "two"].map(|name| {
            let address = address.clone();
            std::thread::spawn(move || request(&address, &format!("POST /{name} HTTP/1.1"), "").2)
        });
        let answers = asks.map(|ask| ask.join().unwrap());
        let failed: Vec<&String> = answers
            .iter()
            .filter(|answer| answer.contains("\"done\":false"))
            .collect();
        assert_eq!(failed.len(), 1, "{answers:?}");
        assert!(
            failed[0].contains("deadlock: ") && failed[0].contains("waits for memory:"),
            "{answers:?}"
        );
        assert_eq!((count("a").trim(), count("b").trim()), (r#"[{"n":1}]"#, r#"[{"n":1}]"#));
    });
    assert!(run.success, "{}", run.stderr);
}

#[test]
fn a_store_that_only_a_listener_or_a_schedule_needs_stays_open() {
    let program = r#"
        local s = schema({ id = types.integer }, { key = "id" })
        do
            local shop = store("memory:shop")
            shop:on_commit(function(tx) print("heard " .. tx.lsn) end)
        end
        do
            local ticks = 0
            store("memory:other"):schedule("tick", "50ms", function()
                ticks = ticks + 1
                print("tick " .. ticks)
                if ticks == 2 then exit(3) end
            end)
        end
        collectgarbage()
        collectgarbage()
        store("memory:shop"):table("orders", s):insert { id = 1 }
        every("1h", function() end)
    "#;
    let (run, _) = run_parts("kept_stores", &[], &[("a.lua", program)]);
    assert_eq!((run.code, &*run.stderr), (Some(3), ""));
    let mut lines: Vec<&str> = run.stdout.lines().collect();
    lines.sort();
    assert_eq!(lines, ["heard 2", "tick 1", "tick 2"]);
    // It ends the other parts too.
    let exits = "every('10ms', function() exit(4) end)";
    let (run, _) = run_parts(
        "exit_parts",
        &[],
        &[("a.lua", "every('1h', function() end)"), ("b.lua", exits)],
    );
    assert_eq!((run.code, &*run.stderr), (Some(4), ""));
}

#[test]
fn a_listener_in_one_part_hears_what_sql_peers_and_requests_write_in_others() {
    let web = free_address();
    let program = format!(
        r#"
-- hawk::listen
local shop = store("shop", {{ keep = "1h" }})
shop:table("orders", schema({{ id = types.integer, by = types.text }}, {{ key = "id" }}))
local heard, last = {{}}, 0
shop:on_commit(function(tx)
    assert(tx.lsn > last, "out of order")
    last = tx.lsn
    for change in tx:changes {{ table = "orders" }} do
        heard[change.after.by] = (heard[change.after.by] or 0) + 1
    end
end)
serve("http://{web}"):get("/heard", function() return heard end)

-- hawk::web
workers(2)
local shop = store("shop")
local orders = shop:table("orders", schema({{ id = types.integer, by = types.text }}, {{ key = "id" }}))
serve("http://{web}"):post("/orders/{{id}}", function(req)
    return orders:insert {{ id = tonumber(req.params.id), by = "web" }}
end)

-- hawk::peers
workers(2)
local shop = store("shop")
orders = shop:table("orders", schema({{ id = types.integer, by = types.text }}, {{ key = "id" }}))
serve("hawk://127.0.0.1:0"):store("shop", shop)

-- hawk::sql
workers(2)
local shop = store("shop")
shop:table("orders", schema({{ id = types.integer, by = types.text }}, {{ key = "id" }}))
serve("postgres://127.0.0.1:0", {{ token = "secret" }}):store("shop", shop)
"#
    );
    let running = Running::start(&dir("parts_heard"), "serve.lua", &program);
    let line = running.line("serving hawk://");
    let peers = line.rsplit("hawk://").next().unwrap().to_string();
    let line = running.line("serving postgres://");
    let sql = line.rsplit("postgres://").next().unwrap().to_string();
    const EACH: usize = 60;
    std::thread::scope(|scope| {
        for client in 0..2 {
            let (web, peers, sql) = (&web, &peers, &sql);
            let ids = move |from: usize| (0..EACH / 2).map(move |n| from + client * 1000 + n);
            scope.spawn(move || {
                for id in ids(10_000) {
                    assert_eq!(request(web, &format!("POST /orders/{id} HTTP/1.1"), "").0, 200);
                }
            });
            scope.spawn(move || {
                let from = ids(20_000).next().unwrap();
                let to = from + EACH / 2 - 1;
                asked(
                    peers,
                    &format!("for id = {from}, {to} do orders:insert {{ id = id, by = 'peer' }} end"),
                );
            });
            scope.spawn(move || {
                let (mut postgres, _) = Postgres::connect(sql, "shop", "secret");
                for id in ids(30_000) {
                    let answers = postgres.query(&format!("insert into orders values ({id}, 'sql')"));
                    assert!(answers[0].starts_with("INSERT 0 1"), "{answers:?}");
                }
                // What it reads next has what it wrote.
                let mine = format!(
                    "select count(*) from orders where id between {} and {}",
                    30_000 + client * 1000,
                    30_999 + client * 1000
                );
                assert_eq!(client_rows(&mut postgres, &mine), format!("= {}", EACH / 2));
            });
        }
    });
    let wanted = serde_json::json!({ "peer": EACH, "sql": EACH, "web": EACH });
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let heard = request(&web, "GET /heard HTTP/1.1", "").2;
        let sorted: serde_json::Value = serde_json::from_str(&heard).unwrap();
        if sorted == wanted {
            break;
        }
        assert!(std::time::Instant::now() < end, "heard {heard}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    running.stop();
}

/// The one row that `query` gives.
fn client_rows(client: &mut Postgres, query: &str) -> String {
    client
        .query(query)
        .into_iter()
        .find(|answer| answer.starts_with("= "))
        .unwrap()
}

#[test]
fn parts_share_a_mirror_and_make_transactions_of_two_stores() {
    let dir = dir("parts_mirror");
    let (primary, address) = kept(&dir, "data", "127.0.0.1:0", "");
    let web = free_address();
    let program = format!(
        r#"
-- hawk::one
local copy = mirror("hawk://{address}/shop", "copy", {{ name = "parts" }})
local orders = copy:table("orders", schema({{ id = types.integer, qty = types.integer }}, {{ key = "id" }}))
serve("http://{web}"):get("/one", function()
    return orders:rows():select {{ n = count() }}
end)
-- hawk::two
workers(2)
local copy = mirror("hawk://{address}/shop", "copy", {{ name = "parts" }})
local orders = copy:table("orders", schema({{ id = types.integer, qty = types.integer }}, {{ key = "id" }}))
serve("http://{web}"):get("/two", function()
    return orders:rows():select {{ n = count() }}
end)
"#
    );
    let running = Running::start(&dir, "mirrors.lua", &program);
    running.line("serving http://");
    asked(&address, "for id = 1, 50 do orders:insert { id = id, qty = id } end");
    for path in ["/one", "/two", "/two", "/two"] {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while request(&web, &format!("GET {path} HTTP/1.1"), "").2.trim() != r#"[{"n":50}]"# {
            assert!(std::time::Instant::now() < end, "{path} is behind");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    running.stop();
    primary.stop();
    // Each copy moves from one store to the other, so that the sum stays as it is.
    let program = r#"
-- hawk::setup
local s = schema({ id = types.integer, n = types.integer }, { key = "id" })
store("left"):table("t", s):insert { id = 1, n = 1000 }
store("right"):table("t", s):insert { id = 1, n = 0 }
-- hawk::move
workers(3)
local s = schema({ id = types.integer, n = types.integer }, { key = "id" })
local left, right = store("left"), store("right")
local a, b = left:table("t", s), right:table("t", s)
local tm = transactions(left, { right = right })
local moved = 0
while moved < 40 do
    local done, why = pcall(tm.run, tm, function(tx)
        a:update { id = 1, n = a:get(1).n - 1 }
        tx:with("right", function() b:update { id = 1, n = b:get(1).n + 1 } end)
    end)
    if done then moved = moved + 1
    elseif not tostring(why):find("prepared") and not tostring(why):find("deadlock") then error(why) end
end
-- hawk::sum
local s = schema({ id = types.integer, n = types.integer }, { key = "id" })
print(store("left"):table("t", s):get(1).n, store("right"):table("t", s):get(1).n)
"#;
    let (run, _) = run_parts("parts_two_stores", &[], &[("a.lua", program)]);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.stdout, "880\t120\n", "{}", run.stderr);
}

#[test]
fn a_table_divided_into_partitions_reads_as_before_and_can_be_divided_again() {
    let dir = dir("partitions");
    let run = |options: &str, rest: &str| {
        let program = format!(
            r#"
            local shop = store("{}")
            local s = schema({{ customer = types.text, id = types.integer, qty = types.integer }},
                {{ key = {{ "customer", "id" }}, index = {{ "qty" }} }})
            local orders = shop:table("orders", s, {options})
            {rest}
            "#,
            dir.join("shop").display()
        );
        hawk(&["-o", "csv", &program], "")
    };
    let made = run(
        "{ partition = \"customer\" }",
        r#"
        shop:transaction(function()
            for id = 1, 300 do orders:insert { customer = "c" .. id % 7, id = id, qty = id % 10 } end
        end)
        print(orders:rows():where |customer == "c3" and id < 20|:explain())
        "#,
    );
    assert!(made.success, "{}", made.stderr);
    assert!(
        made.stdout.contains("orders, 1 of 16 partitions"),
        "{}{}",
        made.stdout,
        made.stderr
    );
    let read = r#"
        orders:rows():where |id > 280|:write()
        orders:rows():where |qty == 4 and customer == "c3"|:select { n = count(), least = min("id") }:write()
        print(orders:get { customer = "c3", id = 3 }.qty)
    "#;
    let expected = run("{ partition = \"customer\" }", read);
    assert!(expected.success, "{}", expected.stderr);
    assert!(expected.stdout.contains("c0,287,7"), "{}", expected.stdout);
    for options in ["{}", "{ partition = \"id\" }", "{ partition = \"customer\" }"] {
        let again = run(options, read);
        assert!(again.success, "{options}: {}", again.stderr);
        assert_eq!(again.stdout, expected.stdout, "{options}");
    }
    let moved = run(
        "{ partition = \"customer\" }",
        &format!("print(orders:rows():where |customer == \"c3\"|:explain())\n{read}"),
    );
    assert!(moved.stdout.contains("1 of 16 partitions"), "{}", moved.stdout);
    let program = format!(
        r#"
        local shop = store("{}")
        shop:repartition(64)
        local s = schema({{ customer = types.text, id = types.integer, qty = types.integer }},
            {{ key = {{ "customer", "id" }}, index = {{ "qty" }} }})
        local orders = shop:table("orders", s, {{ partition = "customer" }})
        print(orders:rows():where |customer == "c3"|:explain())
        print(pcall(shop.repartition, shop, 8))
        {read}
        "#,
        dir.join("shop").display()
    );
    let moved = hawk(&["-o", "csv", &program], "");
    assert!(moved.success, "{}", moved.stderr);
    assert!(moved.stdout.contains("1 of 64 partitions"), "{}", moved.stdout);
    assert!(
        moved.stdout.contains("orders has partitions already"),
        "{}",
        moved.stdout
    );
    assert!(moved.stdout.ends_with(&expected.stdout), "{}", moved.stdout);
    let kept = run(
        "{ partition = \"customer\" }",
        "print(orders:rows():where |customer == \"c3\"|:explain())",
    );
    assert!(kept.stdout.contains("1 of 64 partitions"), "{}", kept.stdout);
    let refused = run("{ partition = \"qty\" }", "");
    assert!(
        refused
            .stderr
            .contains("partition = \"qty\" needs qty in the key, which is customer, id"),
        "{}",
        refused.stderr
    );
    let refused = run("{ partition = \"customer\", engine = \"columns\" }", "");
    assert!(
        refused.stderr.contains("table: partition is for a table of rows"),
        "{}",
        refused.stderr
    );
}

#[test]
fn parts_write_partitions_at_once_and_each_transaction_is_whole() {
    let program = r#"
local N, EACH = 12, 60
local shop = store("shop")
local divided = { partition = "customer" }
local accounts = shop:table("accounts", schema({ customer = types.text, amount = types.integer }, { key = "customer" }), divided)
local moves = shop:table("moves", schema({ customer = types.text, id = types.integer { serial = true }, amount = types.integer },
    { key = { "customer", "id" }, index = { "amount" } }), divided)
local totals = shop:table("totals", schema({ id = types.integer, n = types.integer }, { key = "id" }))
local ended = store("memory:ended"):table("ended", schema({ id = types.integer { serial = true } }, { key = "id" }))
shop:once("accounts", function()
    for i = 0, N - 1 do accounts:insert { customer = "c" .. i, amount = 0 } end
end)
local function total(rows)
    local sum = 0
    rows:each(function(row) sum = sum + row.amount end)
    return sum
end
local function add(customer, amount)
    local account = accounts:get(customer)
    accounts:update { customer = customer, amount = account.amount + amount }
    moves:insert { customer = customer, amount = amount }
end
local timer
timer = every("1ms", function()
    timer:stop()
    for i = 1, EACH do
        local from, to = "c" .. i * 7 % N, "c" .. (i * 5 + 1) % N
        if from ~= to then
            shop:transaction(function()
                add(from, -i)
                add(to, i)
                local moved = total(moves:rows():where |customer == from|)
                assert(moved == accounts:get(from).amount, "an account differs from its moves")
            end, { partitions = { from, to } })
        end
        if i % 20 == 0 then
            accounts:update(|amount ~= 0|, { amount = |amount + 0| })
            shop:transaction(function()
                local counted = totals:get(1)
                totals:upsert { id = 1, n = (counted and counted.n or 0) + 1 }
                local sum = total(accounts:rows())
                assert(sum == 0, "the accounts add up to " .. sum)
            end, { tables = { totals } })
            moves:insert { { customer = "x" .. i, amount = 1 }, { customer = "y" .. i, amount = 1 }, { customer = "z" .. i, amount = 1 } }
        end
    end
    if ended:insert {}.id < 3 then return end
    print(totals:get(1).n, total(moves:rows():where |amount == 1 and customer >= "x"|))
    for _, why in ipairs { { partitions = 5 }, { partitions = { {} } }, { tables = { "totals" } } } do
        local _, refused = pcall(shop.transaction, shop, function() end, why)
        print(refused)
    end
    exit()
end)
"#;
    let (run, _) = run_parts(
        "parts_partitions",
        &[],
        &[("a.lua", program), ("b.lua", program), ("c.lua", program)],
    );
    assert_eq!((run.code, &*run.stderr), (Some(0), ""), "{}", run.stdout);
    assert!(run.stdout.starts_with("9\t27\n"), "{}", run.stdout);
    let refusals = [
        "transaction: partitions is a list of values",
        "accounts: customer: ",
        "tables is a list of tables of rows of the store",
    ];
    for refusal in refusals {
        assert!(run.stdout.contains(refusal), "{refusal}: {}", run.stdout);
    }
}

/// Runs `args` with `live()` in the program, reads `lines` lines of its output, calls
/// `then`, and so on for each step, then stops it with SIGTERM and returns what else it
/// wrote and whether it ended well.
fn live(args: &[&str], steps: Vec<(usize, Box<dyn FnOnce()>)>) -> (Vec<String>, Run) {
    use std::io::{BufRead, BufReader, Read};
    let mut child = Command::new(env!("CARGO_BIN_EXE_hawk"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut read = Vec::new();
    for (lines, then) in steps {
        for _ in 0..lines {
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            read.push(line.trim_end().to_string());
        }
        then();
    }
    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let output = child.wait_with_output().unwrap();
    let run = Run {
        stdout: rest,
        stderr: String::from_utf8(output.stderr).unwrap(),
        success: output.status.success(),
        code: output.status.code(),
    };
    (read, run)
}

#[test]
fn a_live_stream_keeps_its_groups_up_to_date_as_a_file_grows() {
    let dir = dir("live_groups");
    let log = file(&dir, "access.log", "a 1\nb 2\na 3\n");
    let append = |text: &'static str| {
        let log = log.clone();
        Box::new(move || {
            let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        }) as Box<dyn FnOnce()>
    };
    let program = "{ k = 1, n = count(), total = sum(2) }:sort { 'k' }:live()";
    let (read, run) = live(
        &["-o", "csv", program, &log],
        vec![(3, append("b 5\n")), (2, append("c 1\n")), (1, Box::new(|| {}))],
    );
    assert_eq!(
        read,
        ["k,n,total,sign", "a,2,4,1", "b,1,2,1", "b,1,2,-1", "b,2,7,1", "c,1,1,1"],
        "{}",
        run.stderr
    );
    assert!(run.success && run.stdout.is_empty(), "{} {}", run.stdout, run.stderr);
    let orders = file(&dir, "orders.csv", "k,v\na,1\n");
    let more = orders.clone();
    let (read, run) = live(
        &["-o", "csv", "{ 'k', total = sum('v') }:live()", &orders],
        vec![
            (
                2,
                Box::new(move || {
                    let mut file = fs::OpenOptions::new().append(true).open(&more).unwrap();
                    file.write_all(b"a,4\n").unwrap();
                }),
            ),
            (2, Box::new(|| {})),
        ],
    );
    assert_eq!(read, ["k,total,sign", "a,1,1", "a,1,-1", "a,5,1"], "{}", run.stderr);
    // From its end, a file keeps its header row and leaves out the line being written.
    let ending = file(&dir, "ending.csv", "k,v\na,1\na,");
    let added = ending.clone();
    let (read, run) = live(
        &[
            "-o",
            "csv",
            "{ n = count(), total = sum('v') }:live { from = 'end' }",
            &ending,
        ],
        vec![
            (
                2,
                Box::new(move || {
                    let mut file = fs::OpenOptions::new().append(true).open(&added).unwrap();
                    file.write_all(b"7\na,4\n").unwrap();
                }),
            ),
            (2, Box::new(|| {})),
        ],
    );
    assert_eq!(read, ["n,total,sign", "0,0,1", "0,0,-1", "1,4,1"], "{}", run.stderr);
    let program = "where 'r[2] > 1' { k = 1 }:live()";
    let (read, run) = live(&["-o", "csv", program, &log], vec![(4, Box::new(|| {}))]);
    assert_eq!(read, ["k", "b", "a", "b"], "{}", run.stderr);
    assert!(run.success, "{}", run.stderr);
    for (program, inputs, expected) in [
        (
            "{ 1 }:distinct():live()",
            1,
            "live: distinct() does not run in a live stream yet",
        ),
        ("{ 1 }:live():head(2)", 1, "live: live() is the last step of a stream"),
        ("{ 1 }:live()", 2, "live: a live stream reads one input, not 2"),
        (
            "{ 1 }:live { from = 'middle' }",
            1,
            r#"live: "from" is "start" or "end""#,
        ),
    ] {
        let mut args = vec![program];
        args.extend(std::iter::repeat_n(log.as_str(), inputs));
        let error = failure(&args, "");
        assert!(error.contains(expected), "{program}: {error}");
    }
    let yaml = file(&dir, "a.yaml", "a: 1\n");
    let error = failure(&["{ 1 }:live()", &yaml], "");
    assert!(
        error.contains("live: a live stream reads CSV, TSV, JSON lines, logfmt or text, not yaml"),
        "{error}"
    );
}

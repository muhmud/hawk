//! hawk's streams run from a program in Rust, with no Lua.

use std::fs;

use hawk::stream::{col, computed, count, desc, expression, sum, Acted, Stream, Value};

fn orders() -> Stream {
    let rows = [
        ["ann", "uk", "3"],
        ["bo", "fr", "1"],
        ["ann", "uk", "5"],
        ["cy", "de", "2"],
        ["bo", "fr", "4"],
    ]
    .map(|[customer, country, qty]| {
        vec![
            Value::Str(customer.to_string().into()),
            Value::Str(country.to_string().into()),
            Value::Int(qty.parse().unwrap()),
        ]
    });
    Stream::rows(&["customer", "country", "qty"], rows).unwrap()
}

fn json(rows: &[Value<'static>]) -> String {
    rows.iter()
        .map(|row| row.text().into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_closure_filters_and_aggregates_group() {
    let rows = orders()
        .filter(|row| Ok(row.named("qty") != Value::Int(1)))
        .select([col("customer"), sum("qty").named("total"), count().named("n")])
        .sort([desc("total")])
        .collect()
        .unwrap();
    assert_eq!(
        json(&rows),
        r#"{"customer":"ann","total":8,"n":2}
{"customer":"bo","total":4,"n":1}
{"customer":"cy","total":2,"n":1}"#
    );
}

#[test]
fn a_native_expression_filters_and_computes() {
    let rows = orders()
        .filter_where("qty >= 3 and country ~= 'de'")
        .unwrap()
        .select([
            col("customer"),
            expression("double", "qty * 2").unwrap(),
            computed("loud", |row| {
                Ok(Value::Str(row.named("customer").text().to_uppercase().into()))
            }),
        ])
        .collect()
        .unwrap();
    assert_eq!(
        json(&rows),
        r#"{"customer":"ann","double":6,"loud":"ANN"}
{"customer":"ann","double":10,"loud":"ANN"}
{"customer":"bo","double":8,"loud":"BO"}"#
    );
}

#[test]
fn a_map_drops_and_adds_rows() {
    let rows = orders()
        .map(|row, emitted| {
            if row.named("country").text() == "de" {
                return Ok(Acted::Drop);
            }
            if row.named("qty") == Value::Int(5) {
                emitted.push(Value::Object(
                    vec![("note".to_string(), Value::Str("big".into()))].into(),
                ));
            }
            Ok(Acted::Same)
        })
        .collect()
        .unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[2].text(), r#"{"note":"big"}"#);
}

#[test]
fn a_stream_writes_a_file_that_another_reads() {
    let dir = std::env::temp_dir().join(format!("hawk-rust-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("totals.csv");
    orders()
        .select([col("country"), sum("qty").named("total")])
        .write(&path)
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "country,total\nuk,8\nfr,5\nde,2\n");
    let rows = Stream::read(&path)
        .filter_where("total > 4")
        .unwrap()
        .collect()
        .unwrap();
    assert_eq!(
        json(&rows),
        "{\"country\":\"uk\",\"total\":8}\n{\"country\":\"fr\",\"total\":5}"
    );
    fs::remove_dir_all(&dir).unwrap();
}

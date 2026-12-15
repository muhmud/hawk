//! REST over views: `server:view("/orders", orders, { key = "id" })` answers `GET
//! /orders` with the rows of a stream, filtered, sorted, paged and narrowed by the
//! query string, and `GET /orders/{id}` with one row.
//!
//! Glossary:
//!   filter    a query parameter that names a column, written as PostgREST writes it,
//!             e.g. `qty=gt.5`, `customer=in.(ann,bob)` or `note=not.is.null`
//!   reserved  the parameters that are not filters: `select`, `order`, `limit` and
//!             `offset`
//!   key       the column that `/path/{key}` finds a row by
//!
//! NOTE: what a client sends reaches Lua only as a checked column name or as a quoted
//! literal; see `name()` and `literal()`. A filter on a column the stream lacks matches
//! no row, as a missing column is nil.

use mlua::{Function, Lua, Table, Value};

use super::stream::Stream;

/// A stream served by `view()`.
pub(super) struct View {
    pub stream: Stream,
    pub key: Option<String>,
    /// The most rows a request gets, and the number it gets without a `limit`.
    pub limit: Option<u64>,
}

/// What a request asked for that cannot be given, which is answered with 400.
pub(super) type Refused = String;

impl View {
    /// `view(path, stream [, options])`, checked when it is called.
    pub fn new(stream: Stream, options: Option<Table>) -> mlua::Result<View> {
        let failed = |message: String| mlua::Error::runtime(format!("view: {message}"));
        let mut view = View {
            stream,
            key: None,
            limit: None,
        };
        for pair in options.iter().flat_map(|options| options.pairs::<String, Value>()) {
            match pair? {
                (key, Value::String(column)) if key == "key" => {
                    let column = column.to_str()?.to_string();
                    name(&column).map_err(failed)?;
                    view.key = Some(column);
                }
                (key, Value::Integer(limit)) if key == "limit" && limit > 0 => view.limit = Some(limit as u64),
                (key, value) if key == "key" || key == "limit" => {
                    return Err(failed(format!("bad value for {key}: {}", value.to_string()?)))
                }
                (key, _) => return Err(failed(format!("unknown option \"{key}\"; it takes key and limit"))),
            }
        }
        Ok(view)
    }

    /// The rows that `query`, the names and values of a query string, asks for.
    pub fn rows(&self, lua: &Lua, query: &[(String, String)]) -> mlua::Result<Result<Stream, Refused>> {
        let mut stream = self.stream.clone();
        let (mut select, mut order, mut limit, mut offset) = (None, None, self.limit, None);
        for (parameter, value) in query {
            match parameter.as_str() {
                "select" => select = Some(value),
                "order" => order = Some(value),
                "limit" | "offset" => {
                    let Ok(count) = value.parse::<u64>() else {
                        return Ok(Err(format!("{parameter} is a whole number, not \"{value}\"")));
                    };
                    match parameter.as_str() {
                        "limit" => limit = Some(self.limit.map_or(count, |most| count.min(most))),
                        _ => offset = Some(count),
                    }
                }
                column => match filter(column, value) {
                    Ok(test) => stream = stream.filter(lua, Value::String(lua.create_string(&test)?))?,
                    Err(refused) => return Ok(Err(refused)),
                },
            }
        }
        if let Some(order) = order {
            let keys = lua.create_table()?;
            let desc: Function = lua.named_registry_value::<Table>(super::ENVIRONMENT)?.get("desc")?;
            for key in order.split(',').filter(|key| !key.is_empty()) {
                let (column, descending) = match key.rsplit_once('.') {
                    Some((column, "desc")) => (column, true),
                    Some((column, "asc")) => (column, false),
                    _ => (key, false),
                };
                if let Err(refused) = name(column) {
                    return Ok(Err(refused));
                }
                match descending {
                    true => keys.push(desc.call::<Value>(column)?)?,
                    false => keys.push(column)?,
                }
            }
            if keys.raw_len() > 0 {
                stream = stream.sort(lua, keys)?;
            }
        }
        if let Some(offset) = offset {
            stream = stream.skip(offset);
        }
        if let Some(limit) = limit {
            stream = stream.head(limit);
        }
        if let Some(select) = select {
            let columns = lua.create_table()?;
            for column in select.split(',').filter(|column| !column.is_empty()) {
                if let Err(refused) = name(column) {
                    return Ok(Err(refused));
                }
                columns.push(column)?;
            }
            if columns.raw_len() > 0 {
                stream = stream.select(lua, columns)?;
            }
        }
        Ok(Ok(stream))
    }

    /// The row whose key is `value`, as the stream of at most one row.
    pub fn one(&self, lua: &Lua, value: &str) -> mlua::Result<Stream> {
        let key = self.key.as_deref().expect("a view with a key");
        let test = format!("{key} == {}", literal(value));
        Ok(self
            .stream
            .filter(lua, Value::String(lua.create_string(&test)?))?
            .head(1))
    }
}

/// `text` if it can name a column in an expression: names joined by dots, e.g.
/// `customer.name`, none of them a word of Lua.
fn name(text: &str) -> Result<(), Refused> {
    const WORDS: &[&str] = &[
        "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local", "nil",
        "not", "or", "repeat", "return", "then", "true", "until", "while",
    ];
    let plain = |part: &str| {
        part.chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && part
                .chars()
                .all(|letter| letter.is_ascii_alphanumeric() || letter == '_')
            && !WORDS.contains(&part)
    };
    match text.split('.').all(plain) {
        true => Ok(()),
        false => Err(format!("\"{text}\" is not a column that can be named here")),
    }
}

/// `value` as a Lua literal: a number if `-v` would read it as one, e.g. `12.5`, and
/// otherwise a quoted string, so that no value is read as code. `007` is text.
fn literal(value: &str) -> String {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (unsigned, None),
    };
    let unpadded = |whole: &str| digits(whole) && (whole == "0" || !whole.starts_with('0'));
    let whole = match mantissa.split_once('.') {
        Some((whole, fraction)) => unpadded(whole) && digits(fraction),
        None => unpadded(mantissa),
    };
    let exponent = exponent.is_none_or(|exponent| digits(exponent.strip_prefix(['-', '+']).unwrap_or(exponent)));
    if whole && exponent {
        return value.to_string();
    }
    let mut quoted = String::from("\"");
    for byte in value.bytes() {
        match byte {
            b' '..=b'~' if byte != b'"' && byte != b'\\' => quoted.push(byte as char),
            byte => quoted.push_str(&format!("\\{byte:03}")),
        }
    }
    quoted.push('"');
    quoted
}

/// The expression that a filter on `column` with `value` tests, e.g. `qty > 5` for
/// `qty=gt.5`. A value with no operator is `eq`.
fn filter(column: &str, value: &str) -> Result<String, Refused> {
    name(column)?;
    let (negated, value) = match value.strip_prefix("not.") {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let (operator, operand) = value.split_once('.').unwrap_or(("eq", value));
    let compare = |symbol: &str| format!("{column} {symbol} {}", literal(operand));
    let test = match operator {
        "eq" => compare("=="),
        "neq" => compare("~="),
        "gt" => compare(">"),
        "gte" => compare(">="),
        "lt" => compare("<"),
        "lte" => compare("<="),
        "in" => {
            let listed = operand
                .strip_prefix('(')
                .and_then(|rest| rest.strip_suffix(')'))
                .unwrap_or(operand);
            let tests: Vec<String> = listed
                .split(',')
                .map(|item| format!("{column} == {}", literal(item)))
                .collect();
            format!("({})", tests.join(" or "))
        }
        "is" => match operand {
            "null" => format!("{column} == nil"),
            "true" => format!("{column} == true"),
            "false" => format!("{column} == false"),
            other => return Err(format!("is takes null, true or false, not \"{other}\"")),
        },
        "like" | "ilike" => {
            let mut pattern = String::from("^");
            for letter in operand.chars() {
                match letter {
                    '*' => pattern.push_str(".*"),
                    letter if "^$()%.[]+-?".contains(letter) => {
                        pattern.push('%');
                        pattern.push(letter);
                    }
                    letter => pattern.push(letter),
                }
            }
            pattern.push('$');
            match operator {
                "like" => format!(
                    "({column} ~= nil and string.find(tostring({column}), {}) ~= nil)",
                    literal(&pattern)
                ),
                _ => format!(
                    "({column} ~= nil and string.find(string.lower(tostring({column})), {}) ~= nil)",
                    literal(&pattern.to_lowercase())
                ),
            }
        }
        // A value with a dot but no operator, such as `version=1.2`, is compared whole.
        _ => format!("{column} == {}", literal(value)),
    };
    Ok(match negated {
        true => format!("not ({test})"),
        false => test,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_are_expressions_of_checked_names_and_quoted_values() {
        assert_eq!(filter("qty", "gt.5").unwrap(), "qty > 5");
        assert_eq!(filter("customer", "ann").unwrap(), "customer == \"ann\"");
        assert_eq!(filter("version", "1.2").unwrap(), "version == 1.2");
        assert_eq!(filter("id", "007").unwrap(), "id == \"007\"");
        assert_eq!(filter("id", "0.5").unwrap(), "id == 0.5");
        assert_eq!(
            filter("customer", "in.(ann,bob)").unwrap(),
            "(customer == \"ann\" or customer == \"bob\")"
        );
        assert_eq!(filter("note", "not.is.null").unwrap(), "not (note == nil)");
        assert_eq!(filter("customer.name", "eq.x").unwrap(), "customer.name == \"x\"");
        assert_eq!(
            filter("name", "eq.\") or true or (\"").unwrap(),
            "name == \"\\034) or true or (\\034\""
        );
        assert_eq!(literal("a\\b\n"), "\"a\\092b\\010\"");
        assert_eq!(literal("1e5"), "1e5");
        assert_eq!(literal("1e"), "\"1e\"");
        assert_eq!(literal("-3.5"), "-3.5");
        assert_eq!(literal("inf"), "\"inf\"");
        assert!(filter("qty)", "1").is_err());
        assert!(filter("end", "1").is_err());
        assert!(filter("qty", "is.maybe").is_err());
    }
}

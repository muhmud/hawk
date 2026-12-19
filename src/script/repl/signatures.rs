//! What hawk's functions and methods take, shown while one is being called in the
//! full-screen REPL: dimmed after `(` or `{` and in the input's border.
//!
//! signature   what a function takes, starting with the bracket a call opens with,
//!             e.g. `(column, n, default)` for `lag`
//!
//! NOTE: keep these in step with the guide in `docs/src` when a function's arguments change.

/// The signature of each function and method, by name.
const SIGNATURES: &[(&str, &str)] = &[
    // Reading and making streams.
    (
        "source",
        "(path, { format =, header =, columns =, rows =, table =, query = })",
    ),
    ("from", "{ { column = value, ... }, ... }"),
    (
        "connect",
        "(\"hawk://:7070/store\" or \"https://host/path\", { token =, timeout =, headers =, compress = })",
    ),
    ("run", "(function(...) ... end, ...)"),
    ("pipelined", "()"),
    ("reader", "(name)"),
    ("readers", "()"),
    (
        "mirror",
        "(\"hawk://:7070/store\" or { url, ... }, dir, { name =, token =, live =, replace =, mirrors = })",
    ),
    ("mirrors", "()"),
    ("query", "(sql, ...)"),
    ("execute", "(sql, ...)"),
    ("transactions", "(store, { name = participant, ... })"),
    ("with", "(participant, function, ...)"),
    ("recover", "()"),
    ("pending", "()"),
    ("prepare", "(id, function, ...)"),
    ("commit", "(id)"),
    ("rollback", "(id)"),
    ("prepared", "()"),
    ("promote", "{ others = { url, ... }, force = true }"),
    ("status", "()"),
    ("follow", "(function(tx) ... end, { live = false, tries = 10 })"),
    ("seek", "(lsn)"),
    // Methods of a stream.
    ("select", "{ column, name = expression, matching \"regex\", ... }"),
    ("where", "(condition, { name = aggregate:over(column) })"),
    ("map", "(function(r, state, emit) ... end)"),
    ("update", "{ name = expression, ... }"),
    ("insert", "({ row, ... } or stream or function(r, state, emit) ... end)"),
    ("merge", "(other, { key = column, matched = true, unmatched = true })"),
    ("each", "(function(r, state) ... end)"),
    ("drop", "{ column, ... }"),
    ("sort", "{ column, desc \"column\", nulls_first \"column\", ... }"),
    ("head", "(n)"),
    ("tail", "(n)"),
    ("skip", "(n)"),
    ("sample", "(n or fraction, seed)"),
    ("distinct", "({ column, ... })"),
    ("join", "(other, column or { left =, right =, kind = \"left\" })"),
    ("concat", "(other)"),
    ("union", "(other)"),
    ("intersect", "(other)"),
    ("except", "(other)"),
    ("summarize", "({ statistic, ... })"),
    ("rollup", "()"),
    ("cube", "()"),
    ("grouping_sets", "{ { column, ... }, ... }"),
    ("unnest", "(column, { keep_empty = true })"),
    ("pivot", "{ column, on = column, value = aggregate }"),
    ("unpivot", "{ column, ..., name = column, value = column }"),
    ("reduce", "(initial, |total, r => ...|)"),
    ("between", "(start, finish)"),
    ("stop", "(condition)"),
    ("expect", "{ column, ... }"),
    ("write", "(path, { format = })"),
    ("format", "(template, column, ...)"),
    ("snapshot", "()"),
    ("begin", "(function(s) ... end)"),
    ("finish", "(function(s, emit) ... end)"),
    ("match", "(condition) action ..."),
    ("match_all", "(condition) action ..."),
    ("threads", "(n)"),
    ("window", "{ by = column, order = { column, ... } }"),
    ("over", "(column, ...)"),
    // Aggregates.
    ("count", "(column)"),
    ("count_distinct", "(column)"),
    ("sum", "(column)"),
    ("avg", "(column)"),
    ("min", "(column)"),
    ("max", "(column)"),
    ("median", "(column)"),
    ("stddev", "(column)"),
    ("variance", "(column)"),
    ("first", "(column)"),
    ("last", "(column)"),
    ("percentile", "(column, fraction)"),
    ("string_agg", "(column, separator)"),
    // Windows.
    ("row_number", "()"),
    ("rank", "()"),
    ("dense_rank", "()"),
    ("percent_rank", "()"),
    ("cume_dist", "()"),
    ("ntile", "(n)"),
    ("lag", "(column, n, default)"),
    ("lead", "(column, n, default)"),
    ("first_value", "(column)"),
    ("last_value", "(column)"),
    ("nth_value", "(column, n)"),
    // Values.
    ("cast", "(column, type, ...)"),
    ("bucket", "(column, size)"),
    ("days", "(n)"),
    ("hours", "(n)"),
    ("minutes", "(n)"),
    ("seconds", "(n)"),
    ("desc", "(column)"),
    ("nulls_first", "(column)"),
    ("enum", "{ value, ... }"),
    ("like", "(text, pattern)"),
    ("matches", "(text, pattern)"),
    ("capture", "(text, pattern)"),
    ("scan", "(text, pattern)"),
    ("split", "(text, pattern)"),
    ("replace", "(text, pattern, with)"),
    ("object", "(list)"),
    ("get", "(value, path)"),
    ("set", "(value, path, x)"),
    ("del", "(value, path)"),
    ("has", "(row, field)"),
    ("walk", "(value, function)"),
    ("paths", "(value)"),
    ("keys", "(value)"),
    ("values", "(value)"),
    ("entries", "(value)"),
    ("print", "(...)"),
    ("exit", "(status)"),
];

/// The signature of the function called `name`.
pub fn of(name: &str) -> Option<&'static str> {
    SIGNATURES
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, signature)| *signature)
}

/// The function whose call the end of `before` is inside, and where its bracket opened,
/// e.g. `where` and 14 for `orders:where('qty > 5 and `. Brackets in strings are not
/// told apart.
pub fn call(before: &str) -> Option<(&str, usize)> {
    let mut depth = 0;
    for (at, letter) in before.char_indices().rev() {
        match letter {
            ')' | '}' | ']' => depth += 1,
            '(' | '{' | '[' if depth > 0 => depth -= 1,
            '(' | '{' => {
                let name = before[..at].trim_end();
                let start = name
                    .char_indices()
                    .rev()
                    .take_while(|(_, letter)| letter.is_alphanumeric() || *letter == '_')
                    .last()
                    .map(|(start, _)| start)?;
                let name = &name[start..];
                return of(name).map(|_| (name, at));
            }
            '[' => return None,
            _ => {}
        }
    }
    None
}

/// What is shown after the cursor when it is just after the bracket that opens a call,
/// e.g. `condition)` after `where(`, or the whole signature if the call opens with the
/// other bracket.
pub fn ghost(before: &str) -> Option<String> {
    let (name, at) = call(before)?;
    if !before[at + 1..].trim().is_empty() {
        return None;
    }
    let signature = of(name)?;
    let opened = before[at..].chars().next()?;
    match signature.starts_with(opened) {
        true => {
            let rest = &signature[opened.len_utf8()..];
            let typed_space = before.ends_with(' ');
            Some(match typed_space {
                true => rest.trim_start().to_string(),
                false => rest.to_string(),
            })
        }
        false if signature.starts_with('{') => Some(format!("  {name} {signature}")),
        false => Some(format!("  {name}{signature}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_call_the_cursor_is_in_is_found() {
        assert_eq!(call("orders:where('qty > 5 and "), Some(("where", 12)));
        assert_eq!(call("select { n = count(), "), Some(("select", 7)));
        assert_eq!(call("select { n = count("), Some(("count", 18)));
        assert_eq!(call("x = 1"), None);
        assert_eq!(call("mine(1, "), None);
    }

    #[test]
    fn the_rest_of_a_signature_follows_an_opening_bracket() {
        assert_eq!(ghost("s:head(").as_deref(), Some("n)"));
        assert_eq!(
            ghost("select { ").as_deref(),
            Some("column, name = expression, matching \"regex\", ... }")
        );
        assert_eq!(ghost("s:head(3").as_deref(), None);
        assert_eq!(ghost("lag {").as_deref(), Some("  lag(column, n, default)"));
    }
}

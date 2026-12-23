//! What the side panel shows besides the reference: a tip at its top, which changes as
//! entries run, and things to try while the cursor is on nothing the reference has.
//!
//! tip    a line of advice and the code it is about, e.g. `Ctrl-R searches the entries
//!        typed before`. Tips about what the history shows in use come last.
//! start  the things to try and the ways to get help, under the tip

use super::reference;

/// What is shown under the tip: a heading, or code followed by what it does.
pub const START: [(&str, &str); 15] = [
    ("Things to try", ""),
    (".sample", "makes orders, customers and a store to try things on"),
    ("orders:where |qty > 2|", "the rows that pass a test"),
    ("orders { \"customer\", n = count() }", "a row for each customer"),
    ("orders:join(customers, \"customer\")", "rows of two streams paired"),
    (
        "source(\"sales.csv\")",
        "reads CSV, JSON, Parquet, Excel, SQLite and more",
    ),
    ("store(\"shop\")", "tables on disk, with transactions"),
    ("serve(\"http://127.0.0.1:8080\")", "answers HTTP while you work"),
    ("Getting help", ""),
    ("?name", "what a name takes, gives and does, with an example"),
    ("??name", "the parts of the guide that name it"),
    ("?", "every name"),
    ("Tab", "completes, and says what each choice does"),
    (".help", "commands and keys"),
    ("F2", "hides this panel, and shows it again"),
];

/// Tips that are not about one entry of the reference: what each is about, as the
/// history would show it in use, the advice, and code.
const TIPS: [(&str, &str, &str); 13] = [
    ("??", "`??name` shows the parts of the guide that name it.", "??join"),
    (
        "Ctrl-X",
        "Ctrl-X shows the last table on the whole screen, where / searches and y copies.",
        "",
    ),
    ("Ctrl-R", "Ctrl-R searches the entries you typed before.", ""),
    ("Ctrl-E", "Ctrl-E edits the entry in $EDITOR, for a long one.", ""),
    (
        "snapshot",
        "`:snapshot()` reads a file once and holds its rows, so later entries are quick.",
        "big = source(\"big.csv\"):snapshot()",
    ),
    (
        ".format",
        "`.format csv` shows results as CSV. json, yaml and text work too.",
        ".format json",
    ),
    (
        "summarize",
        "`:summarize()` gives each column's type, nulls and spread.",
        "orders:summarize()",
    ),
    (
        "window",
        "An aggregate with `:window` is worked out for each row from the rows around it.",
        "orders { \"id\", so_far = sum(\"qty\"):window { order = \"id\" } }",
    ),
    (
        "pivot",
        "`:pivot` turns the values of a column into columns.",
        "orders:pivot { \"customer\", on = \"item\", value = sum(\"qty\") }",
    ),
    (
        "write",
        "`:write()` writes a stream to a file, in the format its name gives.",
        "orders:write(\"orders.parquet\")",
    ),
    (
        "serve",
        "A server keeps answering between entries, and a route defined again replaces the last.",
        "api = serve(\"http://127.0.0.1:8080\")\napi:get(\"/orders\", function() return orders end)",
    ),
    (
        "store",
        "A store keeps tables on disk. Its writes are transactions, and its log can be followed.",
        "shop = store(\"shop\", { keep = \"7d\" })",
    ),
    ("mcp", "`hawk mcp` lets an AI assistant query files with hawk.", ""),
];

/// The kinds whose entries make tips: what a program starts with and what streams,
/// stores and tables do.
const TIPPED: [&str; 7] = [
    "functions",
    "aggregates",
    "windows",
    "stream",
    "store-functions",
    "store",
    "table",
];

/// The tips in the order to show them, as text whose first line is the advice and whose
/// other lines are code. Those about names the history does not use come first, the
/// others after, and the tips of entries are shuffled by `seed`.
pub fn tips(history: &[String], seed: u64) -> Vec<String> {
    let used = |name: &str| {
        history.iter().any(|entry| {
            entry.match_indices(name).any(|(at, _)| {
                let word = |letter: char| letter.is_alphanumeric() || letter == '_';
                let before = entry[..at].chars().next_back();
                let after = entry[at + name.len()..].chars().next();
                !(name.ends_with(word) && after.is_some_and(word))
                    && !(name.starts_with(word) && before.is_some_and(word))
            })
        })
    };
    let mut fresh = Vec::new();
    let mut stale = Vec::new();
    for (name, advice, code) in TIPS {
        let tip = match code.is_empty() {
            true => advice.to_string(),
            false => format!("{advice}\n{code}"),
        };
        match used(name) {
            true => stale.push(tip),
            false => fresh.push(tip),
        }
    }
    let mut entries: Vec<&reference::Entry> = reference::entries()
        .iter()
        .filter(|entry| TIPPED.contains(&entry.kind) && !entry.example.is_empty())
        .collect();
    shuffle(&mut entries, seed);
    for entry in entries {
        let tip = format!("`{}`: {}\n{}", entry.name, entry.summary(), entry.example.join("\n"));
        match used(entry.name) {
            true => stale.push(tip),
            false => fresh.push(tip),
        }
    }
    fresh.extend(stale);
    fresh
}

/// Puts `items` in an order that `seed` gives, by a Fisher-Yates shuffle with a
/// xorshift generator.
fn shuffle<T>(items: &mut [T], seed: u64) {
    let mut state = seed | 1;
    for last in (1..items.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        items.swap(last, (state % (last as u64 + 1)) as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tips_of_names_in_use_come_last() {
        let tips = tips(&[], 7);
        assert!(tips[0].starts_with("`??name`"));
        assert_eq!(tips, super::tips(&[], 7));
        assert_ne!(tips, super::tips(&[], 8));
        let tips = super::tips(
            &["??join".to_string(), "orders:join(customers, 'customer')".to_string()],
            7,
        );
        assert!(tips[0].starts_with("Ctrl-X"));
        let join = tips.iter().position(|tip| tip.starts_with("`join`")).unwrap();
        let guide = tips.iter().position(|tip| tip.starts_with("`??name`")).unwrap();
        let where_ = tips.iter().position(|tip| tip.starts_with("`where`")).unwrap();
        assert!(where_ < guide && where_ < join);
    }
}

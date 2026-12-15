//! The kinds of the pieces of an entry's Lua, for colouring it as it is typed.
//!
//! piece   a run of characters of one kind on one line, e.g. a string `'qty > 5'`
//!
//! It is a scanner, not a parser: it knows keywords, hawk's functions and methods,
//! strings, numbers and comments, and
//! a long string or comment (`[[ … ]]`, `--[[ … ]]`) that runs over several lines.

use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Plain,
    Keyword,
    /// A function or method of hawk's, e.g. `select`.
    Hawk,
    Text,
    Number,
    Comment,
}

const KEYWORDS: [&str; 22] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local", "nil",
    "not", "or", "repeat", "return", "then", "true", "until", "while",
];

/// `entry` with `local` taken off the declarations at its top level, outside every
/// function and block, so that the names they declare are kept for later entries,
/// e.g. `local v = 1` is `v = 1` and `local function f() end` is `function f() end`.
pub fn top_level_globals(entry: &str) -> String {
    let lines: Vec<String> = entry.split('\n').map(str::to_string).collect();
    let pieces = pieces(&lines, &HashSet::new());
    let mut depth = 0usize;
    let mut out = Vec::with_capacity(lines.len());
    for (line, pieces) in lines.iter().zip(&pieces) {
        let letters: Vec<char> = line.chars().collect();
        let mut kept = String::new();
        let mut at = 0;
        for (start, end, kind) in pieces {
            if *kind != Kind::Keyword {
                continue;
            }
            let word: String = letters[*start..*end].iter().collect();
            match word.as_str() {
                // `while` and `for` open their block at `do`, and `elseif` adds none.
                "function" | "do" | "if" | "repeat" => depth += 1,
                "end" | "until" => depth = depth.saturating_sub(1),
                "local" if depth == 0 => {
                    kept.extend(&letters[at..*start]);
                    at = *end;
                    while at < letters.len() && letters[at].is_whitespace() {
                        at += 1;
                    }
                }
                _ => {}
            }
        }
        kept.extend(&letters[at..]);
        out.push(kept);
    }
    out.join("\n")
}

/// The pieces of each line of `lines`, as places in characters and kinds. `hawk` is
/// the names of hawk's functions and methods.
pub fn pieces(lines: &[String], hawk: &HashSet<String>) -> Vec<Vec<(usize, usize, Kind)>> {
    // The kind and closing of a long string or comment open at the end of a line.
    let mut open: Option<(Kind, String)> = None;
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let letters: Vec<char> = line.chars().collect();
        let mut pieces = Vec::new();
        let mut at = 0;
        if let Some((kind, closing)) = open.take() {
            match find(&letters, 0, &closing) {
                Some(end) => {
                    pieces.push((0, end, kind));
                    at = end;
                }
                None => {
                    pieces.push((0, letters.len(), kind));
                    open = Some((kind, closing));
                    out.push(pieces);
                    continue;
                }
            }
        }
        while at < letters.len() {
            let letter = letters[at];
            let start = at;
            let rest = &letters[at..];
            if rest.starts_with(&['-', '-']) {
                let (level, long) = long_bracket(&letters, at + 2);
                if long {
                    let closing = format!("]{}]", "=".repeat(level));
                    match find(&letters, at + 4 + level, &closing) {
                        Some(end) => at = end,
                        None => {
                            at = letters.len();
                            open = Some((Kind::Comment, closing));
                        }
                    }
                } else {
                    at = letters.len();
                }
                pieces.push((start, at, Kind::Comment));
            } else if letter == '[' && long_bracket(&letters, at).1 {
                let level = long_bracket(&letters, at).0;
                let closing = format!("]{}]", "=".repeat(level));
                match find(&letters, at + 2 + level, &closing) {
                    Some(end) => at = end,
                    None => {
                        at = letters.len();
                        open = Some((Kind::Text, closing));
                    }
                }
                pieces.push((start, at, Kind::Text));
            } else if letter == '"' || letter == '\'' {
                at += 1;
                while at < letters.len() && letters[at] != letter {
                    at += if letters[at] == '\\' { 2 } else { 1 };
                }
                at = (at + 1).min(letters.len());
                pieces.push((start, at, Kind::Text));
            } else if letter.is_ascii_digit() || (letter == '.' && rest.get(1).is_some_and(char::is_ascii_digit)) {
                while at < letters.len() && (letters[at].is_ascii_alphanumeric() || letters[at] == '.') {
                    at += 1;
                }
                pieces.push((start, at, Kind::Number));
            } else if letter.is_alphabetic() || letter == '_' {
                while at < letters.len() && (letters[at].is_alphanumeric() || letters[at] == '_') {
                    at += 1;
                }
                let word: String = letters[start..at].iter().collect();
                let kind = match (KEYWORDS.contains(&word.as_str()), hawk.contains(&word)) {
                    (true, _) => Kind::Keyword,
                    (false, true) => Kind::Hawk,
                    (false, false) => Kind::Plain,
                };
                pieces.push((start, at, kind));
            } else {
                at += 1;
                pieces.push((start, at, Kind::Plain));
            }
        }
        out.push(pieces);
    }
    out
}

/// The level of a long bracket opening at `at`, e.g. 1 for `[=[`, and whether there is
/// one.
fn long_bracket(letters: &[char], at: usize) -> (usize, bool) {
    if letters.get(at) != Some(&'[') {
        return (0, false);
    }
    let mut level = 0;
    while letters.get(at + 1 + level) == Some(&'=') {
        level += 1;
    }
    (level, letters.get(at + 1 + level) == Some(&'['))
}

/// The place after the first `closing` at or after `from`.
fn find(letters: &[char], from: usize, closing: &str) -> Option<usize> {
    let closing: Vec<char> = closing.chars().collect();
    (from..=letters.len().saturating_sub(closing.len()))
        .find(|at| letters[*at..].starts_with(&closing))
        .map(|at| at + closing.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_locals_become_globals() {
        assert_eq!(top_level_globals("local v = from {}"), "v = from {}");
        assert_eq!(
            top_level_globals("local function f() local x = 1 end"),
            "function f() local x = 1 end"
        );
        assert_eq!(
            top_level_globals("for i = 1, 2 do\n  local x = i\nend\nlocal y = 2"),
            "for i = 1, 2 do\n  local x = i\nend\ny = 2"
        );
        assert_eq!(top_level_globals("x = 'local y'"), "x = 'local y'");
    }

    fn kinds(line: &str) -> Vec<(String, Kind)> {
        let letters: Vec<char> = line.chars().collect();
        pieces(&[line.to_string()], &HashSet::from(["where".to_string()]))[0]
            .iter()
            .filter(|(start, end, kind)| {
                *kind != Kind::Plain || letters[*start..*end].iter().any(|l| l.is_alphanumeric())
            })
            .map(|(start, end, kind)| (letters[*start..*end].iter().collect(), *kind))
            .collect()
    }

    #[test]
    fn keywords_strings_numbers_and_comments_are_told_apart() {
        assert_eq!(
            kinds("local n = where 'qty > 5' -- note"),
            [
                ("local".to_string(), Kind::Keyword),
                ("n".to_string(), Kind::Plain),
                ("where".to_string(), Kind::Hawk),
                ("'qty > 5'".to_string(), Kind::Text),
                ("-- note".to_string(), Kind::Comment),
            ]
        );
        assert_eq!(
            kinds("x1 = 2.5"),
            [("x1".to_string(), Kind::Plain), ("2.5".to_string(), Kind::Number)]
        );
    }

    #[test]
    fn a_long_string_runs_over_lines() {
        let lines = ["a = [[one".to_string(), "two]] b".to_string()];
        let pieces = pieces(&lines, &HashSet::new());
        assert_eq!(pieces[0].last(), Some(&(4, 9, Kind::Text)));
        assert_eq!(pieces[1][0], (0, 5, Kind::Text));
    }
}

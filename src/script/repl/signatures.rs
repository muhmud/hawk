//! What hawk's functions and methods take, shown while one is being called in the
//! full-screen REPL: dimmed after `(` or `{` and in the input's border. They come from
//! the reference; see `reference`.
//!
//! signature   what a function takes, starting with the bracket a call opens with,
//!             e.g. `(column, n, default)` for `lag`

use super::reference;

/// The signature of the function or method called `name`: a function's, or else that
/// of the first method of the name in the reference.
pub fn of(name: &str) -> Option<&'static str> {
    reference::function(name)
        .or_else(|| reference::named(name).first().copied())
        .map(reference::Entry::signature)
        .filter(|signature| signature.starts_with(['(', '{']))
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

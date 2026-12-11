//! Paths into nested values, as written in a `select` column, e.g. `customer.country`
//! or `items[2].qty`.

use anyhow::{bail, Result};

use crate::value::Value;

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Key(String),
    /// A 0-based position, or negative to count from the end. Written 1-based, so `[2]`
    /// is `Index(1)` and `[-1]` is `Index(-1)`.
    Index(i64),
}

/// Parses a path of keys separated by dots, with indexes and quoted keys in brackets,
/// e.g. `a.b[2]["first-name"]`.
pub fn parse(text: &str) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(inner) = rest.strip_prefix('[') {
            let (step, after) = bracketed(inner)?;
            steps.push(step);
            rest = after;
            continue;
        }
        let key = match steps.is_empty() {
            true => rest,
            false => match rest.strip_prefix('.') {
                Some(key) => key,
                None => bail!("expected \".\" or \"[\" before \"{rest}\""),
            },
        };
        let end = key.find(['.', '[']).unwrap_or(key.len());
        if end == 0 {
            bail!("empty name");
        }
        steps.push(Step::Key(key[..end].to_string()));
        rest = &key[end..];
    }
    if steps.is_empty() {
        bail!("empty name");
    }
    Ok(steps)
}

/// Parses what follows a `[`, and returns the step with the text after its `]`.
fn bracketed(text: &str) -> Result<(Step, &str)> {
    if let Some(quote) = text.chars().next().filter(|quote| matches!(quote, '"' | '\'')) {
        let Some(end) = text[1..].find(quote) else {
            bail!("unclosed {quote}");
        };
        return match text[end + 2..].strip_prefix(']') {
            Some(after) => Ok((Step::Key(text[1..end + 1].to_string()), after)),
            None => bail!("expected \"]\" after the quoted name"),
        };
    }
    let Some(end) = text.find(']') else {
        bail!("unclosed \"[\"");
    };
    match text[..end].trim().parse::<i64>() {
        Ok(0) => bail!("positions start at 1"),
        Ok(index) if index > 0 => Ok((Step::Index(index - 1), &text[end + 1..])),
        Ok(index) => Ok((Step::Index(index), &text[end + 1..])),
        Err(_) => bail!("expected a position or a quoted name in \"[{}]\"", &text[..end]),
    }
}

/// Follows `steps` into `value`. A step that does not apply gives `Value::Null`.
pub fn walk<'a>(value: Value<'a>, steps: &[Step]) -> Value<'a> {
    let mut value = value;
    for step in steps {
        let next = match step {
            Step::Key(key) => value.field(key),
            Step::Index(index) => value.item(*index),
        };
        match next {
            Some(next) => value = next,
            None => return Value::Null,
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> Step {
        Step::Key(name.to_string())
    }

    #[test]
    fn parses_keys_and_indexes() {
        assert_eq!(parse("a").unwrap(), [key("a")]);
        assert_eq!(
            parse("a.b[2].c").unwrap(),
            [key("a"), key("b"), Step::Index(1), key("c")]
        );
        assert_eq!(parse("items[-1]").unwrap(), [key("items"), Step::Index(-1)]);
        assert_eq!(parse("[1][2]").unwrap(), [Step::Index(0), Step::Index(1)]);
        assert_eq!(parse(r#"a["x.y"]['z']"#).unwrap(), [key("a"), key("x.y"), key("z")]);
    }

    #[test]
    fn rejects_malformed_paths() {
        for text in ["", "a.", ".a", "a..b", "a[0]", "a[x]", "a[1", "a[1]b", "a[\"x]"] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}

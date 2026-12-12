//! Text matching for programs, backed by the `regex` crate.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use mlua::{Error, Lua, MultiValue, Table, Value};
use regex::Regex;

/// The compiled form of each pattern a program has used.
#[derive(Default)]
struct Patterns(RefCell<HashMap<String, Rc<Regex>>>);

impl Patterns {
    fn get(&self, pattern: &str) -> mlua::Result<Rc<Regex>> {
        if let Some(regex) = self.0.borrow().get(pattern) {
            return Ok(regex.clone());
        }
        let regex =
            Regex::new(pattern).map_err(|error| Error::runtime(format!("\"{pattern}\" is not a pattern: {error}")))?;
        let regex = Rc::new(regex);
        self.0.borrow_mut().insert(pattern.to_string(), regex.clone());
        Ok(regex)
    }
}

/// The regular expression that matches what a SQL `LIKE` pattern does, where `%` is any
/// text and `_` any one character.
fn like(pattern: &str) -> String {
    let mut regex = String::from("(?s)^");
    for letter in pattern.chars() {
        match letter {
            '%' => regex.push_str(".*"),
            '_' => regex.push('.'),
            letter => regex.push_str(&regex::escape(letter.encode_utf8(&mut [0; 4]))),
        }
    }
    regex + "$"
}

/// The text of a value a program gave to match, or `None` for nil.
fn text(lua: &Lua, value: Value) -> mlua::Result<Option<String>> {
    match value {
        Value::Nil => Ok(None),
        value => lua.coerce_string(value.clone())?.map_or_else(
            || value.to_string().map(Some),
            |text| Ok(Some(text.to_str()?.to_string())),
        ),
    }
}

/// Sets the text functions in `env`. Each takes nil for its text and gives nil, or false
/// for a test.
///   matches(text, pattern)         whether the pattern is found
///   like(text, pattern)            whether the whole text fits a SQL `LIKE` pattern
///   capture(text, pattern)         the groups of the first find, or all of it if the
///                                  pattern has no groups
///   replace(text, pattern, with)   every find replaced, where `$1` is the first group
///   split(text, pattern)           the pieces between finds, as a list
pub fn define(lua: &Lua, env: &Table) -> mlua::Result<()> {
    let patterns = Rc::new(Patterns::default());
    let known = patterns.clone();
    env.set(
        "matches",
        lua.create_function(move |lua, (value, pattern): (Value, String)| match text(lua, value)? {
            Some(text) => Ok(known.get(&pattern)?.is_match(&text)),
            None => Ok(false),
        })?,
    )?;
    let known = patterns.clone();
    env.set(
        "like",
        lua.create_function(move |lua, (value, pattern): (Value, String)| match text(lua, value)? {
            Some(text) => Ok(known.get(&like(&pattern))?.is_match(&text)),
            None => Ok(false),
        })?,
    )?;
    let known = patterns.clone();
    env.set(
        "capture",
        lua.create_function(move |lua, (value, pattern): (Value, String)| {
            let Some(text) = text(lua, value)? else {
                return Ok(MultiValue::new());
            };
            let regex = known.get(&pattern)?;
            let Some(found) = regex.captures(&text) else {
                return Ok(MultiValue::new());
            };
            let first = if found.len() > 1 { 1 } else { 0 };
            let mut groups = MultiValue::new();
            for group in (first..found.len()).map(|group| found.get(group)) {
                groups.push_back(match group {
                    Some(group) => Value::String(lua.create_string(group.as_str())?),
                    None => Value::Nil,
                });
            }
            Ok(groups)
        })?,
    )?;
    let known = patterns.clone();
    env.set(
        "scan",
        lua.create_function(move |lua, (value, pattern): (Value, String)| {
            let found = lua.create_table()?;
            found.set_metatable(Some(super::row::array_meta(lua)?))?;
            let Some(text) = text(lua, value)? else {
                return Ok(found);
            };
            let regex = known.get(&pattern)?;
            for matched in regex.captures_iter(&text) {
                let group = |group: usize| match matched.get(group) {
                    Some(group) => Ok(Value::String(lua.create_string(group.as_str())?)),
                    None => Ok::<_, mlua::Error>(Value::NULL),
                };
                found.raw_push(match matched.len() {
                    1 => group(0)?,
                    2 => group(1)?,
                    groups => {
                        let parts = lua.create_table()?;
                        parts.set_metatable(Some(super::row::array_meta(lua)?))?;
                        for index in 1..groups {
                            parts.raw_push(group(index)?)?;
                        }
                        Value::Table(parts)
                    }
                })?;
            }
            Ok(found)
        })?,
    )?;
    let known = patterns.clone();
    env.set(
        "replace",
        lua.create_function(
            move |lua, (value, pattern, with): (Value, String, String)| match text(lua, value)? {
                Some(text) => Ok(Some(
                    known.get(&pattern)?.replace_all(&text, with.as_str()).into_owned(),
                )),
                None => Ok(None),
            },
        )?,
    )?;
    env.set(
        "split",
        lua.create_function(move |lua, (value, pattern): (Value, String)| match text(lua, value)? {
            Some(text) => Ok(Some(
                patterns
                    .get(&pattern)?
                    .split(&text)
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            )),
            None => Ok(None),
        })?,
    )
}

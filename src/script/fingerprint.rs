//! Fingerprints of the program's functions, by which the Luas of a program tell whether they
//! declare a table with the same ones; see `schema::Callback`.
//!
//! A function's fingerprint is a hash of its compiled form and of what it captures. Two copies
//! of a function on other lines have the same one, as it leaves out line numbers and where the
//! function finds what it captures.
//!
//! NOTE: it does not see what a function reads of the program's globals, or a captured local
//! that changes later.

use std::collections::HashSet;
use std::ffi::c_void;

use mlua::{Function, Lua, Value};

use super::row::upvalues;
use crate::schema::hash_of;

/// The fingerprint of `function`, or none if it is not one of Lua's, or captures too much.
pub(super) fn of(lua: &Lua, function: &Function) -> Option<u128> {
    let mut hashing = Hashing {
        lua,
        bytes: Vec::new(),
        seen: HashSet::new(),
    };
    hashing.function(function)?;
    Some(hash_of(&hashing.bytes))
}

/// The bytes of captured tables and functions past which there is no fingerprint.
const MOST: usize = 1 << 20;

struct Hashing<'l> {
    lua: &'l Lua,
    bytes: Vec<u8>,
    /// The tables and functions met, which may hold one another.
    seen: HashSet<*const c_void>,
}

impl Hashing<'_> {
    fn function(&mut self, function: &Function) -> Option<()> {
        if !self.seen.insert(function.to_pointer()) {
            return Some(());
        }
        let dumped = function.dump(true);
        let mut code = Code { left: &dumped };
        code.header()?;
        code.function(&mut self.bytes, true)?;
        for upvalue in upvalues(self.lua, function).ok()? {
            match upvalue.name.as_str() {
                // The program's globals.
                "_ENV" => self.bytes.push(b'G'),
                _ => self.value(&upvalue.value)?,
            }
        }
        Some(())
    }

    fn value(&mut self, value: &Value) -> Option<()> {
        match value {
            Value::Nil => self.bytes.push(b'n'),
            Value::Boolean(value) => self.bytes.extend([b'b', *value as u8]),
            Value::Integer(value) => self.sized(b'i', &value.to_le_bytes()),
            Value::Number(value) => self.sized(b'f', &value.to_le_bytes()),
            Value::String(text) => self.sized(b's', &text.as_bytes()),
            Value::Function(function) => {
                self.bytes.push(b'F');
                // One that is not Lua's, such as `string.lower`, adds no more.
                if !function.info().what.eq("C") {
                    self.function(function)?;
                }
            }
            Value::Table(table) => {
                self.bytes.push(b'T');
                if !self.seen.insert(table.to_pointer()) {
                    return Some(());
                }
                // Two Luas may list the same fields in another order.
                let mut fields = Vec::new();
                let mut whole = Some(());
                table
                    .for_each::<Value, Value>(|name, value| {
                        let before = std::mem::take(&mut self.bytes);
                        whole = whole.and_then(|()| self.value(&name)).and_then(|()| self.value(&value));
                        fields.push(std::mem::replace(&mut self.bytes, before));
                        Ok(())
                    })
                    .ok()?;
                whole?;
                fields.sort();
                fields.iter().for_each(|field| self.sized(b'=', field));
            }
            _ => self.bytes.push(b'u'),
        }
        (self.bytes.len() <= MOST).then_some(())
    }

    fn sized(&mut self, kind: u8, bytes: &[u8]) {
        self.bytes.push(kind);
        self.bytes.extend((bytes.len() as u64).to_le_bytes());
        self.bytes.extend_from_slice(bytes);
    }
}

/// What `string.dump()` gives, read as `ldump.c` writes it, without debug information.
struct Code<'d> {
    left: &'d [u8],
}

impl<'d> Code<'d> {
    fn take(&mut self, count: usize) -> Option<&'d [u8]> {
        let (taken, left) = self.left.split_at_checked(count)?;
        self.left = left;
        Some(taken)
    }

    /// The bytes of a number, and the number.
    fn number(&mut self) -> Option<(&'d [u8], usize)> {
        let count = self.left.iter().position(|byte| byte & 0x80 != 0)? + 1;
        let bytes = self.take(count)?;
        let add = |number: usize, byte: &u8| number.checked_mul(128)?.checked_add(usize::from(byte & 0x7f));
        Some((bytes, bytes.iter().try_fold(0, add)?))
    }

    fn header(&mut self) -> Option<()> {
        // The signature, the version, the format, a check of 6 bytes, three sizes, two numbers
        // of 8 bytes and the count of what the function captures.
        let header = self.take(4 + 1 + 1 + 6 + 3 + 8 + 8 + 1)?;
        (header[4] == 0x54 && header[12..15] == [4, 8, 8]).then_some(())
    }

    fn text(&mut self, out: &mut Vec<u8>) -> Option<()> {
        let (size, length) = self.number()?;
        out.extend_from_slice(size);
        out.extend_from_slice(self.take(length.saturating_sub(1))?);
        Some(())
    }

    /// Adds a function to `out`. `outer` is whether it is not within another, as where one that
    /// is within finds what it captures is a part of what it does.
    fn function(&mut self, out: &mut Vec<u8>, outer: bool) -> Option<()> {
        self.text(out)?;
        // Its first and last lines.
        self.number()?;
        self.number()?;
        out.extend_from_slice(self.take(3)?);
        let (bytes, count) = self.number()?;
        out.extend_from_slice(bytes);
        out.extend_from_slice(self.take(count.checked_mul(4)?)?);
        let (bytes, count) = self.number()?;
        out.extend_from_slice(bytes);
        for _ in 0..count {
            let kind = self.take(1)?;
            out.extend_from_slice(kind);
            match kind[0] {
                0x03 | 0x13 => out.extend_from_slice(self.take(8)?),
                0x04 | 0x14 => self.text(out)?,
                _ => {}
            }
        }
        let (bytes, count) = self.number()?;
        out.extend_from_slice(bytes);
        let captured = self.take(count.checked_mul(3)?)?;
        if !outer {
            out.extend_from_slice(captured);
        }
        let (bytes, count) = self.number()?;
        out.extend_from_slice(bytes);
        for _ in 0..count {
            self.function(out, false)?;
        }
        // The debug information, which is four empty lists.
        (0..4).try_for_each(|_| self.number().filter(|(_, count)| *count == 0).map(|_| ()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print(text: &str) -> Option<u128> {
        let lua = Lua::new();
        let function: Function = lua.load(text).eval().unwrap();
        of(&lua, &function)
    }

    #[test]
    fn a_function_is_known_by_what_it_does_and_captures() {
        let same = print("return function(v) return v > 1 end");
        assert!(same.is_some());
        assert_eq!(
            same,
            print("local unused = 5\n\n\nreturn function(value)\n  return value > 1\nend")
        );
        assert_ne!(same, print("return function(v) return v > 2 end"));
        assert_ne!(same, print("return function(v) return v >= 1 end"));
        let most = |most: &str| {
            print(&format!(
                "local other, most = 1, {most}; most = most; return function(v) return v < most end"
            ))
        };
        assert_eq!(most("5"), most("5"));
        assert_ne!(most("5"), most("6"));
        assert_ne!(most("5"), most("\"5\""));
    }

    #[test]
    fn a_helper_and_a_table_that_are_captured_are_a_part_of_it() {
        let helped = |by: &str| {
            print(&format!(
                "local function double(v) return v * {by} end\nreturn function(v) return double(v) > 3 end"
            ))
        };
        assert_eq!(helped("2"), helped("2"));
        assert_ne!(helped("2"), helped("3"));
        let of = |fields: &str| {
            print(&format!(
                "local known = {{ {fields} }}; return function(v) return known[v] end"
            ))
        };
        assert_eq!(of("a = 1, b = 2"), of("b = 2, a = 1"));
        assert_ne!(of("a = 1, b = 2"), of("a = 1, b = 3"));
        // One that captures itself.
        assert!(print("local f; f = function(v) return v == 0 or f(v - 1) end; return f").is_some());
    }
}

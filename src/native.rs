//! Expressions of a row that hawk works out itself, a column at a time, where Lua would
//! be called once for each row.
//!
//! Glossary:
//!   body       the text of a lambda's expression, e.g. `price * qty > 100`
//!   native     an expression hawk can work out: columns, numbers and text joined by
//!              `+ - * /`, the comparisons, `and`, `or`, `not` and brackets
//!   vector     the values of one column, or of part of an expression, for every row
//!              of a batch
//!   give up    to return `None`, which leaves the rows to Lua. Every case whose
//!              result is not certain to be Lua's gives up: a null, a name that is not
//!              a column, a decimal that stops being small, a comparison Lua refuses.
//!
//! NOTE: what `evaluate()` gives must be what the lambda gives for each row. Where
//! Lua's rule is not written here in full, the code gives up.

use std::borrow::Cow;
use std::cmp::Ordering;

use anyhow::Result;

use crate::decimal::{Decimal, MANTISSA, SCALE};
use crate::record::Layout;
use crate::scalar;
use crate::simd::{self, Join, Test, Work};
use crate::stage::{Batch, Slice};
use crate::value::Value;

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Column(String),
    Int(i64),
    Float(f64),
    Text(String),
    Not(Box<Expr>),
    Negate(Box<Expr>),
    Binary(Op, Box<Expr>, Box<Expr>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

impl Op {
    /// How tightly the operator binds, as in Lua, where all of these join from the
    /// left.
    fn priority(self) -> u8 {
        match self {
            Op::Or => 1,
            Op::And => 2,
            Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge => 3,
            Op::Add | Op::Sub => 10,
            Op::Mul | Op::Div => 11,
        }
    }
}

/// The priority of `not` and unary minus in Lua.
const UNARY: u8 = 12;

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Name(String),
    Int(i64),
    Float(f64),
    Text(String),
    Op(Op),
    Not,
    Open,
    Close,
    Dot,
    OpenIndex,
    CloseIndex,
}

/// The tokens of `body`, or `None` if it holds anything this module does not read.
fn tokens(body: &str) -> Option<Vec<Token>> {
    const KEYWORDS: [&str; 19] = [
        "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local", "nil",
        "repeat", "return", "then", "true", "until", "while",
    ];
    let bytes = body.as_bytes();
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        let next = bytes.get(at + 1).copied();
        let (token, length) = match byte {
            b' ' | b'\t' | b'\n' | b'\r' => {
                at += 1;
                continue;
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let end = at
                    + bytes[at..]
                        .iter()
                        .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
                        .count();
                let token = match &body[at..end] {
                    "and" => Token::Op(Op::And),
                    "or" => Token::Op(Op::Or),
                    "not" => Token::Not,
                    name if KEYWORDS.contains(&name) => return None,
                    name => Token::Name(name.to_string()),
                };
                (token, end - at)
            }
            b'0'..=b'9' => {
                let digits = |from: usize| bytes[from..].iter().take_while(|byte| byte.is_ascii_digit()).count();
                let mut end = at + digits(at);
                let mut whole = true;
                if bytes.get(end) == Some(&b'.') {
                    let fraction = digits(end + 1);
                    if fraction == 0 {
                        return None;
                    }
                    end += 1 + fraction;
                    whole = false;
                }
                if matches!(bytes.get(end), Some(b'e' | b'E')) {
                    let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
                    let exponent = digits(end + 1 + sign);
                    if exponent == 0 {
                        return None;
                    }
                    end += 1 + sign + exponent;
                    whole = false;
                }
                // `0x10`, `1..2` and `12abc` are left to Lua.
                if matches!(bytes.get(end), Some(byte) if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.')) {
                    return None;
                }
                let token = match whole {
                    true => Token::Int(body[at..end].parse().ok()?),
                    false => Token::Float(body[at..end].parse().ok()?),
                };
                (token, end - at)
            }
            b'"' | b'\'' => {
                let length = bytes[at + 1..].iter().position(|other| *other == byte)?;
                let text = &body[at + 1..at + 1 + length];
                if text.contains(['\\', '\n']) {
                    return None;
                }
                (Token::Text(text.to_string()), length + 2)
            }
            b'+' => (Token::Op(Op::Add), 1),
            b'-' if next != Some(b'-') => (Token::Op(Op::Sub), 1),
            b'*' => (Token::Op(Op::Mul), 1),
            b'/' if next != Some(b'/') => (Token::Op(Op::Div), 1),
            b'=' if next == Some(b'=') => (Token::Op(Op::Eq), 2),
            b'~' if next == Some(b'=') => (Token::Op(Op::Ne), 2),
            b'<' if next == Some(b'=') => (Token::Op(Op::Le), 2),
            b'>' if next == Some(b'=') => (Token::Op(Op::Ge), 2),
            b'<' if next != Some(b'<') => (Token::Op(Op::Lt), 1),
            b'>' if next != Some(b'>') => (Token::Op(Op::Gt), 1),
            b'(' => (Token::Open, 1),
            b')' => (Token::Close, 1),
            b'.' if next != Some(b'.') => (Token::Dot, 1),
            b'[' if !matches!(next, Some(b'[' | b'=')) => (Token::OpenIndex, 1),
            b']' => (Token::CloseIndex, 1),
            _ => return None,
        };
        tokens.push(token);
        at += length;
    }
    Some(tokens)
}

struct Parser<'a> {
    tokens: Vec<Token>,
    at: usize,
    /// The name of the lambda's parameter, of which a column is a field, e.g. `r` of
    /// `|r => r.qty * 2|`. Without one a name is a column.
    row: Option<&'a str>,
    /// Names that are not columns whatever the row holds.
    reserved: &'a [&'a str],
}

impl Parser<'_> {
    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.at).cloned();
        self.at += 1;
        token
    }

    fn expect(&mut self, token: Token) -> Option<()> {
        (self.next()? == token).then_some(())
    }

    /// An expression of operators that bind more tightly than `limit`.
    fn expr(&mut self, limit: u8) -> Option<Expr> {
        let mut left = match self.next()? {
            Token::Not => Expr::Not(Box::new(self.expr(UNARY)?)),
            Token::Op(Op::Sub) => match self.expr(UNARY)? {
                Expr::Int(value) => Expr::Int(value.wrapping_neg()),
                Expr::Float(value) => Expr::Float(-value),
                other => Expr::Negate(Box::new(other)),
            },
            Token::Open => {
                let inner = self.expr(0)?;
                self.expect(Token::Close)?;
                inner
            }
            Token::Int(value) => Expr::Int(value),
            Token::Float(value) => Expr::Float(value),
            Token::Text(text) => Expr::Text(text),
            Token::Name(name) => match self.row {
                None if self.reserved.contains(&name.as_str()) => return None,
                None => Expr::Column(name),
                Some(row) if row != name => return None,
                Some(_) => match self.next()? {
                    Token::Dot => match self.next()? {
                        Token::Name(field) => Expr::Column(field),
                        _ => return None,
                    },
                    Token::OpenIndex => match (self.next()?, self.next()?) {
                        (Token::Text(field), Token::CloseIndex) => Expr::Column(field),
                        _ => return None,
                    },
                    _ => return None,
                },
            },
            _ => return None,
        };
        // A column followed by `.`, `[` or `(` is a path or a call.
        if matches!(
            self.tokens.get(self.at),
            Some(Token::Dot | Token::OpenIndex | Token::Open | Token::Text(_))
        ) {
            return None;
        }
        while let Some(Token::Op(op)) = self.tokens.get(self.at).cloned() {
            if op.priority() <= limit {
                break;
            }
            self.at += 1;
            let right = self.expr(op.priority())?;
            left = folded(op, &left, &right).unwrap_or_else(|| Expr::Binary(op, Box::new(left), Box::new(right)));
        }
        Some(left)
    }
}

/// `left op right` for two numbers written in the program, which Lua works out as it
/// compiles: `1 - 0.1` is the float `0.9` before it meets a column.
fn folded(op: Op, left: &Expr, right: &Expr) -> Option<Expr> {
    let float = |expr: &Expr| match expr {
        Expr::Int(value) => Some(*value as f64),
        Expr::Float(value) => Some(*value),
        _ => None,
    };
    Some(match (op, left, right) {
        (Op::Add, Expr::Int(a), Expr::Int(b)) => Expr::Int(a.wrapping_add(*b)),
        (Op::Sub, Expr::Int(a), Expr::Int(b)) => Expr::Int(a.wrapping_sub(*b)),
        (Op::Mul, Expr::Int(a), Expr::Int(b)) => Expr::Int(a.wrapping_mul(*b)),
        (Op::Add, a, b) => Expr::Float(float(a)? + float(b)?),
        (Op::Sub, a, b) => Expr::Float(float(a)? - float(b)?),
        (Op::Mul, a, b) => Expr::Float(float(a)? * float(b)?),
        (Op::Div, a, b) => Expr::Float(float(a)? / float(b)?),
        _ => return None,
    })
}

/// The expression that `body` writes, if it is native. `row` is the name of the
/// lambda's parameter where a column is written as a field of it, and `reserved` are
/// names that are never columns.
pub fn parse(body: &str, row: Option<&str>, reserved: &[&str]) -> Option<Expr> {
    let mut parser = Parser {
        tokens: tokens(body)?,
        at: 0,
        row,
        reserved,
    };
    let expr = parser.expr(0)?;
    (parser.at == parser.tokens.len()).then_some(expr)
}

/// The values of an expression for every row of a batch.
#[derive(Debug)]
pub enum Vector<'a> {
    Int(Cow<'a, [i64]>),
    Float(Cow<'a, [f64]>),
    /// Small decimals as their mantissas, with the scale they share.
    Decimal(Cow<'a, [i64]>, u8),
    Text(Vec<Cow<'a, str>>),
    Bool(Vec<bool>),
}

impl Vector<'_> {
    /// The vector as a column of a batch.
    pub fn slice(&self) -> Slice<'_> {
        match self {
            Vector::Int(values) => Slice::Int64(Cow::Borrowed(values)),
            Vector::Float(values) => Slice::Double(Cow::Borrowed(values)),
            Vector::Decimal(values, scale) => Slice::Decimal64(Cow::Borrowed(values), i64::from(*scale)),
            Vector::Text(values) => Slice::Other(Box::new(|row| Value::Str(Cow::Borrowed(&values[row])))),
            Vector::Bool(values) => Slice::Other(Box::new(|row| Value::Bool(values[row]))),
        }
    }

    /// The rows for which the vector is true as Lua has it. Only `false` is not, as
    /// no value here is nil.
    pub fn chosen(&self, rows: usize) -> Vec<u32> {
        match self {
            Vector::Bool(values) => simd::chosen(values),
            _ => (0..rows as u32).collect(),
        }
    }
}

/// `values` times `by`, a power of ten, with nothing copied when that is 1.
fn wide(values: &[i64], by: i128) -> Cow<'_, [i64]> {
    match by {
        1 => Cow::Borrowed(values),
        by => Cow::Owned(simd::scaled(values, by as i64)),
    }
}

fn power(scale: u8) -> i128 {
    10i128.pow(u32::from(scale))
}

/// `mantissa` if it is that of a small decimal.
fn small(mantissa: i128) -> Option<i64> {
    i64::try_from(mantissa)
        .ok()
        .filter(|mantissa| (-MANTISSA..=MANTISSA).contains(mantissa))
}

/// The column called `name` as a vector, if every row has a value in it of a kind this
/// module works with.
fn column<'a>(name: &str, batch: &'a dyn Batch, layout: &Layout) -> Result<Option<Vector<'a>>> {
    let Some(position) = layout.position(name) else {
        return Ok(None);
    };
    let rows = batch.rows();
    let scaled = |scale: i64| u8::try_from(scale).ok().filter(|scale| *scale <= SCALE);
    let fits = |values: &[i64]| values.iter().all(|value| (-MANTISSA..=MANTISSA).contains(value));
    let vector = match batch.column(position)? {
        Slice::Int64(values) if values.len() == rows => Vector::Int(values),
        Slice::Int32(values) if values.len() == rows => {
            Vector::Int(values.iter().map(|value| i64::from(*value)).collect())
        }
        Slice::Double(values) if values.len() == rows => Vector::Float(values),
        Slice::Decimal64(values, scale) if values.len() == rows && fits(&values) => match scaled(scale) {
            Some(scale) => Vector::Decimal(values, scale),
            None => return Ok(None),
        },
        Slice::Decimal32(values, scale) if values.len() == rows => match scaled(scale) {
            Some(scale) => Vector::Decimal(values.iter().map(|value| i64::from(*value)).collect(), scale),
            None => return Ok(None),
        },
        Slice::Decimal128(values, scale) if values.len() == rows => {
            let mantissas: Option<Vec<i64>> = values.iter().map(|value| small(*value)).collect();
            match (mantissas, scaled(scale)) {
                (Some(mantissas), Some(scale)) => Vector::Decimal(mantissas.into(), scale),
                _ => return Ok(None),
            }
        }
        Slice::Other(value) => {
            let mut texts = Vec::with_capacity(rows);
            for row in 0..rows {
                match value(row) {
                    Value::Str(text) => texts.push(text),
                    _ => return Ok(None),
                }
            }
            Vector::Text(texts)
        }
        _ => return Ok(None),
    };
    Ok(Some(vector))
}

/// Orders an integer and a float by value, as Lua does, where converting the integer
/// to a float could round it. `None` if the float is not a number.
fn int_float(int: i64, float: f64) -> Option<Ordering> {
    if float.is_nan() {
        return None;
    }
    // Every integer of at most 53 bits is a float exactly.
    if int.unsigned_abs() <= 1 << 53 {
        return (int as f64).partial_cmp(&float);
    }
    if float >= 9_223_372_036_854_775_808.0 {
        return Some(Ordering::Less);
    }
    if float < -9_223_372_036_854_775_808.0 {
        return Some(Ordering::Greater);
    }
    // A float this large has no fraction.
    Some(int.cmp(&(float as i64)))
}

fn holds(op: Op, order: Option<Ordering>) -> bool {
    match (op, order) {
        (Op::Ne, order) => order != Some(Ordering::Equal),
        (_, None) => false,
        (Op::Eq, Some(order)) => order.is_eq(),
        (Op::Lt, Some(order)) => order.is_lt(),
        (Op::Le, Some(order)) => order.is_le(),
        (Op::Gt, Some(order)) => order.is_gt(),
        (Op::Ge, Some(order)) => order.is_ge(),
        _ => unreachable!("only comparisons are given an order"),
    }
}

/// How Lua orders a decimal and a float: as floats, and as equal if either is not a
/// number; see `luaO_deccmp()` in hawk's Lua.
fn decimal_float(mantissa: i64, scale: u8, float: f64) -> Option<Ordering> {
    let decimal = mantissa as f64 / power(scale) as f64;
    Some(match (decimal > float, decimal < float) {
        (true, _) => Ordering::Greater,
        (_, true) => Ordering::Less,
        _ => Ordering::Equal,
    })
}

fn compare(op: Op, left: &Vector<'_>, right: &Vector<'_>) -> Option<Vector<'static>> {
    let zipped = |order: &dyn Fn(usize) -> Option<Ordering>, rows: usize| {
        Vector::Bool((0..rows).map(|row| holds(op, order(row))).collect())
    };
    let test = match op {
        Op::Eq => Test::Eq,
        Op::Ne => Test::Ne,
        Op::Lt => Test::Lt,
        Op::Le => Test::Le,
        Op::Gt => Test::Gt,
        _ => Test::Ge,
    };
    let aligned = |a: &[i64], scale: u8, b: &[i64], other: u8| {
        let wider = scale.max(other);
        let (up, down) = (power(wider - scale), power(wider - other));
        // Brought to one scale, the mantissas are compared as whole numbers if
        // neither can pass the largest integer on the way.
        let fits = |values: &[i64], by: i128| i128::from(simd::reach(values)) * by <= i128::from(i64::MAX);
        if fits(a, up) && fits(b, down) {
            return Vector::Bool(simd::wholes(test, &wide(a, up), &wide(b, down)));
        }
        zipped(
            &|row| Some((i128::from(a[row]) * up).cmp(&(i128::from(b[row]) * down))),
            a.len(),
        )
    };
    let flipped = |order: Option<Ordering>| order.map(Ordering::reverse);
    Some(match (left, right) {
        (Vector::Int(a), Vector::Int(b)) => Vector::Bool(simd::wholes(test, a, b)),
        (Vector::Float(a), Vector::Float(b)) => Vector::Bool(simd::floats(test, a, b)),
        (Vector::Int(a), Vector::Float(b)) => zipped(&|row| int_float(a[row], b[row]), a.len()),
        (Vector::Float(a), Vector::Int(b)) => zipped(&|row| flipped(int_float(b[row], a[row])), a.len()),
        (Vector::Decimal(a, scale), Vector::Decimal(b, other)) => aligned(a, *scale, b, *other),
        (Vector::Decimal(a, scale), Vector::Int(b)) => aligned(a, *scale, b, 0),
        (Vector::Int(a), Vector::Decimal(b, scale)) => aligned(a, 0, b, *scale),
        (Vector::Decimal(a, scale), Vector::Float(b)) => zipped(&|row| decimal_float(a[row], *scale, b[row]), a.len()),
        (Vector::Float(a), Vector::Decimal(b, scale)) => {
            zipped(&|row| flipped(decimal_float(b[row], *scale, a[row])), a.len())
        }
        (Vector::Text(a), Vector::Text(b)) => zipped(&|row| Some(a[row].as_bytes().cmp(b[row].as_bytes())), a.len()),
        (Vector::Bool(a), Vector::Bool(b)) if matches!(op, Op::Eq | Op::Ne) => {
            Vector::Bool(a.iter().zip(b).map(|(a, b)| (a == b) == (op == Op::Eq)).collect())
        }
        // A number is never equal to text, and Lua refuses to order them.
        (Vector::Text(values), Vector::Int(_) | Vector::Float(_) | Vector::Decimal(..))
        | (Vector::Int(_) | Vector::Float(_) | Vector::Decimal(..), Vector::Text(values))
            if matches!(op, Op::Eq | Op::Ne) =>
        {
            Vector::Bool(vec![op == Op::Ne; values.len()])
        }
        _ => return None,
    })
}

fn arithmetic(op: Op, left: &Vector<'_>, right: &Vector<'_>) -> Option<Vector<'static>> {
    let work = match op {
        Op::Add => Work::Add,
        Op::Sub => Work::Sub,
        Op::Mul => Work::Mul,
        _ => Work::Div,
    };
    let floats = |values: &Vector<'_>| -> Option<Vec<f64>> {
        match values {
            Vector::Int(values) => Some(values.iter().map(|value| *value as f64).collect()),
            Vector::Float(values) => Some(values.to_vec()),
            _ => None,
        }
    };
    let decimals = |a: &[i64], scale: u8, b: &[i64], other: u8| -> Option<Vector<'static>> {
        let pairs = a.iter().zip(b).map(|(a, b)| (i128::from(*a), i128::from(*b)));
        let (far, further) = (i128::from(simd::reach(a)), i128::from(simd::reach(b)));
        let limit = i128::from(MANTISSA);
        match op {
            Op::Add | Op::Sub => {
                let wider = scale.max(other);
                let (up, down) = (power(wider - scale), power(wider - other));
                // Whole numbers do when no result can pass the largest mantissa.
                if far * up + further * down <= limit {
                    let work = if op == Op::Add { Work::Add } else { Work::Sub };
                    return Some(Vector::Decimal(
                        simd::worked(work, &wide(a, up), &wide(b, down)).into(),
                        wider,
                    ));
                }
                let sign = if op == Op::Add { 1 } else { -1 };
                let mantissas: Option<Vec<i64>> = pairs.map(|(a, b)| small(a * up + sign * b * down)).collect();
                Some(Vector::Decimal(mantissas?.into(), wider))
            }
            Op::Mul if scale + other <= SCALE && far * further <= limit => {
                Some(Vector::Decimal(simd::worked(Work::Mul, a, b).into(), scale + other))
            }
            Op::Mul if scale + other <= SCALE => {
                let mantissas: Option<Vec<i64>> = pairs.map(|(a, b)| small(a * b)).collect();
                Some(Vector::Decimal(mantissas?.into(), scale + other))
            }
            _ => None,
        }
    };
    match (left, right) {
        (Vector::Int(a), Vector::Int(b)) if op != Op::Div => Some(Vector::Int(simd::worked(work, a, b).into())),
        (Vector::Decimal(a, scale), Vector::Decimal(b, other)) => decimals(a, *scale, b, *other),
        (Vector::Decimal(a, scale), Vector::Int(b)) => decimals(a, *scale, b, 0),
        (Vector::Int(a), Vector::Decimal(b, scale)) => decimals(a, 0, b, *scale),
        (a, b) => {
            let (a, b) = (floats(a)?, floats(b)?);
            Some(Vector::Float(simd::worked_floats(work, &a, &b).into()))
        }
    }
}

/// A float written in the program as the small decimal it prints as, which is what it
/// becomes when it meets a decimal; see `scalar::arithmetic()`.
fn printed(float: f64) -> Option<(i64, u8)> {
    match Decimal::from(scalar::decimal_of(float).ok()?) {
        Decimal::Small(mantissa, scale) => Some((mantissa, scale)),
        Decimal::Big(_) => None,
    }
}

/// The values of `expr` for the rows of `batch`, whose columns `layout` names. `None`
/// gives up.
pub fn evaluate<'a>(expr: &Expr, batch: &'a dyn Batch, layout: &Layout) -> Result<Option<Vector<'a>>> {
    let rows = batch.rows();
    Ok(Some(match expr {
        Expr::Column(name) => return column(name, batch, layout),
        Expr::Int(value) => Vector::Int(vec![*value; rows].into()),
        Expr::Float(value) => Vector::Float(vec![*value; rows].into()),
        Expr::Text(text) => Vector::Text(vec![Cow::Owned(text.clone()); rows]),
        Expr::Not(inner) => match evaluate(inner, batch, layout)? {
            Some(Vector::Bool(values)) => Vector::Bool(values.into_iter().map(|value| !value).collect()),
            _ => return Ok(None),
        },
        Expr::Negate(inner) => match evaluate(inner, batch, layout)? {
            Some(Vector::Int(values)) => Vector::Int(values.iter().map(|value| value.wrapping_neg()).collect()),
            Some(Vector::Float(values)) => Vector::Float(values.iter().map(|value| -value).collect()),
            Some(Vector::Decimal(values, scale)) => Vector::Decimal(values.iter().map(|value| -value).collect(), scale),
            _ => return Ok(None),
        },
        Expr::Binary(op, left, right) => {
            let (Some(mut a), Some(mut b)) = (evaluate(left, batch, layout)?, evaluate(right, batch, layout)?) else {
                return Ok(None);
            };
            let result = match op {
                Op::And | Op::Or => match (&a, &b) {
                    (Vector::Bool(a), Vector::Bool(b)) => {
                        let join = if *op == Op::And { Join::And } else { Join::Or };
                        Some(Vector::Bool(simd::joined(join, a, b)))
                    }
                    _ => None,
                },
                Op::Add | Op::Sub | Op::Mul | Op::Div => {
                    // A float meets a decimal only as a number written in the program.
                    let written = |side: &Vector<'_>, other: &Vector<'_>, written: &Expr| match (side, other, written) {
                        (Vector::Float(_), Vector::Decimal(..), Expr::Float(float)) => Some(printed(*float)),
                        _ => None,
                    };
                    let decimal = |(mantissa, scale)| Vector::Decimal(vec![mantissa; rows].into(), scale);
                    match (written(&a, &b, left), written(&b, &a, right)) {
                        (Some(None), _) | (_, Some(None)) => return Ok(None),
                        (Some(Some(parts)), _) => a = decimal(parts),
                        (_, Some(Some(parts))) => b = decimal(parts),
                        _ => {}
                    }
                    arithmetic(*op, &a, &b)
                }
                _ => compare(*op, &a, &b),
            };
            match result {
                Some(result) => result,
                None => return Ok(None),
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_it_can_work_out_and_nothing_else() {
        let column = |name: &str| Box::new(Expr::Column(name.to_string()));
        assert_eq!(
            parse(" price*qty > 8000 and not (a == 'x') ", None, &[]),
            Some(Expr::Binary(
                Op::And,
                Box::new(Expr::Binary(
                    Op::Gt,
                    Box::new(Expr::Binary(Op::Mul, column("price"), column("qty"))),
                    Box::new(Expr::Int(8000))
                )),
                Box::new(Expr::Not(Box::new(Expr::Binary(
                    Op::Eq,
                    column("a"),
                    Box::new(Expr::Text("x".to_string()))
                )))),
            ))
        );
        assert_eq!(
            parse("r.a - -r['b c'] * 2", Some("r"), &[]),
            Some(Expr::Binary(
                Op::Sub,
                column("a"),
                Box::new(Expr::Binary(
                    Op::Mul,
                    Box::new(Expr::Negate(column("b c"))),
                    Box::new(Expr::Int(2))
                )),
            ))
        );
        // Numbers written in the program are worked out first, as Lua does.
        assert_eq!(
            parse("a * (1 - 0.25)", None, &[]),
            Some(Expr::Binary(Op::Mul, column("a"), Box::new(Expr::Float(0.75))))
        );
        assert_eq!(parse("-3 + 1", None, &[]), Some(Expr::Int(-2)));
        assert_eq!(parse("7 / 2", None, &[]), Some(Expr::Float(3.5)));
        for left in [
            "a // 2",
            "a % 2",
            "a ^ 2",
            "a .. b",
            "#a",
            "f(a)",
            "a.b",
            "a[1]",
            "a -- b",
            "0x10",
            "1e",
            "5.",
            "a == nil",
            "true",
            "a and",
            "(a",
            "'a\\n'",
            "[[a]]",
            "a b",
            "r",
            "a:b()",
            "{}",
            "a | b",
            "a ~ b",
            "a << 1",
            "9223372036854775808",
            "a 'x'",
            "",
        ] {
            assert_eq!(parse(left, None, &["r"]), None, "{left}");
        }
        for left in ["a", "r.a.b", "r[1]", "s.a", "r.a + b"] {
            assert_eq!(parse(left, Some("r"), &[]), None, "{left}");
        }
    }

    #[test]
    fn orders_an_integer_and_a_float_by_value() {
        let big = 9_007_199_254_740_993_i64;
        assert_eq!(int_float(big, 9_007_199_254_740_992.0), Some(Ordering::Greater));
        assert_eq!(int_float(i64::MAX, 9_223_372_036_854_775_808.0), Some(Ordering::Less));
        assert_eq!(int_float(i64::MIN, -9_223_372_036_854_775_808.0), Some(Ordering::Equal));
        assert_eq!(int_float(3, 3.5), Some(Ordering::Less));
        assert_eq!(int_float(3, f64::NAN), None);
        assert_eq!(int_float(-5, f64::NEG_INFINITY), Some(Ordering::Greater));
    }
}

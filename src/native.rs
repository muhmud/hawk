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
//!   bounds     the least and greatest value a column can have in a run of rows; see
//!              `excludes()`
//!
//! NOTE: what `evaluate()` gives must be what the lambda gives for each row. Where
//! Lua's rule is not written here in full, the code gives up.

use std::borrow::Cow;
use std::cmp::Ordering;

use anyhow::Result;

use crate::decimal::{Decimal, MANTISSA, SCALE};
use crate::record::{Layout, Record, Row};
use crate::scalar::{self, Scalar};
use crate::simd::{self, Join, Test, Work};
use crate::stage::{Batch, Bounds, Slice, Stage, Summary};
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

/// One row as a batch, for a source that gives rows one at a time, such as CSV.
struct One<'a>(&'a dyn Record);

impl Batch for One<'_> {
    fn rows(&self) -> usize {
        1
    }

    /// A column of no values for a null, which `column()` gives up on.
    fn column(&self, position: usize) -> Result<Slice<'_>> {
        Ok(match self.0.get(position).infer() {
            Value::Null => Slice::Int64(Cow::Owned(Vec::new())),
            Value::Int(value) => Slice::Int64(Cow::Owned(vec![value])),
            Value::Float(value) => Slice::Double(Cow::Owned(vec![value])),
            Value::Scalar(Scalar::Decimal(Decimal::Small(mantissa, scale))) => {
                Slice::Decimal64(Cow::Owned(vec![mantissa]), i64::from(scale))
            }
            _ => Slice::Other(Box::new(move |row| self.value(position, row).infer())),
        })
    }

    fn value(&self, position: usize, _row: usize) -> Value<'_> {
        self.0.get(position)
    }

    fn push(&self, _row: usize, stage: &mut dyn Stage) -> Result<()> {
        stage.push(self.0)
    }
}

/// The value of `expr` for `row`, or `None` to leave the row to Lua.
pub fn value(expr: &Expr, row: Row<'_>) -> Option<Value<'static>> {
    let one = One(row.record);
    let vector = evaluate(expr, &one, row.layout).ok()??;
    Some(match vector {
        Vector::Int(values) => Value::Int(values[0]),
        Vector::Float(values) => Value::Float(values[0]),
        Vector::Decimal(values, scale) => Value::Scalar(Scalar::Decimal(Decimal::Small(values[0], scale))),
        Vector::Text(mut values) => Value::Str(Cow::Owned(values.swap_remove(0).into_owned())),
        Vector::Bool(values) => Value::Bool(values[0]),
    })
}

/// What `expr` can be for the rows that `excludes()` looks at.
#[derive(Clone, Debug)]
enum Range {
    /// A number from `low` to `high`. `whole` is whether it is a Lua integer, and
    /// `nan` whether it may be a float that is not a number, which is outside them.
    Number {
        low: f64,
        high: f64,
        whole: bool,
        decimal: bool,
        nan: bool,
    },
    Text(Vec<u8>, Vec<u8>),
    /// Whether it may be true, and whether it may be false.
    Truth(bool, bool),
}

/// `low` and `high` moved apart by more than the rounding of floats can have moved
/// them, scaled to `size`. A whole number below 2^53 is a float exactly, and is not
/// moved.
fn widened(low: f64, high: f64, size: f64, whole: bool) -> (f64, f64) {
    if whole && size.abs() < 9_007_199_254_740_992.0 {
        return (low, high);
    }
    let slack = size.abs() * 1e-9;
    (low - slack, high + slack)
}

/// What `expr` can be for any row that `summary` describes. `None` if that is not
/// known, or if the row path could fail on such a row, as Lua does on ordering a
/// number and text.
fn range(expr: &Expr, summary: &dyn Summary, layout: &Layout) -> Option<Range> {
    let number = |low: f64, high: f64, whole: bool, decimal: bool, nan: bool| {
        (!low.is_nan() && !high.is_nan()).then_some(Range::Number {
            low,
            high,
            whole,
            decimal,
            nan,
        })
    };
    match expr {
        Expr::Column(name) => match summary.bounds(layout.position(name)?)? {
            Bounds::Int(low, high) => {
                let size = low.unsigned_abs().max(high.unsigned_abs()) as f64;
                let (low, high) = widened(low as f64, high as f64, size, true);
                number(low, high, true, false, false)
            }
            Bounds::Float(low, high) => number(low, high, false, false, true),
            Bounds::Decimal(low, high, scale) => {
                let power = 10f64.powi(i32::try_from(scale).ok()?);
                let (low, high) = (low as f64 / power, high as f64 / power);
                let (low, high) = widened(low, high, low.abs().max(high.abs()), false);
                number(low, high, false, true, false)
            }
            Bounds::Text(low, high) => Some(Range::Text(low, high)),
        },
        Expr::Int(value) => number(*value as f64, *value as f64, true, false, false)
            .map(|range| widen(range, value.unsigned_abs() as f64)),
        Expr::Float(value) => number(*value, *value, false, false, false),
        Expr::Text(text) => Some(Range::Text(text.as_bytes().to_vec(), text.as_bytes().to_vec())),
        Expr::Not(inner) => match range(inner, summary, layout)? {
            Range::Truth(can, cannot) => Some(Range::Truth(cannot, can)),
            _ => None,
        },
        Expr::Negate(inner) => match range(inner, summary, layout)? {
            Range::Number {
                low,
                high,
                whole,
                decimal,
                nan,
            } => number(-high, -low, whole, decimal, nan),
            _ => None,
        },
        Expr::Binary(op, left, right) => {
            let (a, b) = (range(left, summary, layout)?, range(right, summary, layout)?);
            match op {
                Op::And | Op::Or => match (a, b) {
                    (Range::Truth(a, not_a), Range::Truth(b, not_b)) => Some(match op {
                        Op::And => Range::Truth(a && b, not_a || not_b),
                        _ => Range::Truth(a || b, not_a && not_b),
                    }),
                    _ => None,
                },
                Op::Add | Op::Sub | Op::Mul | Op::Div => {
                    let (
                        Range::Number {
                            low: a_low,
                            high: a_high,
                            whole: a_whole,
                            decimal: a_decimal,
                            nan: a_nan,
                        },
                        Range::Number {
                            low: b_low,
                            high: b_high,
                            whole: b_whole,
                            decimal: b_decimal,
                            nan: b_nan,
                        },
                    ) = (a, b)
                    else {
                        return None;
                    };
                    let (low, high) = match op {
                        Op::Add => (a_low + b_low, a_high + b_high),
                        Op::Sub => (a_low - b_high, a_high - b_low),
                        Op::Div if b_low <= 0.0 && b_high >= 0.0 => return None,
                        _ => {
                            let corners = [(a_low, b_low), (a_low, b_high), (a_high, b_low), (a_high, b_high)]
                                .map(|(a, b)| if *op == Op::Mul { a * b } else { a / b });
                            let low = corners.iter().copied().fold(f64::INFINITY, f64::min);
                            let high = corners.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                            if corners.iter().any(|corner| corner.is_nan()) {
                                return None;
                            }
                            (low, high)
                        }
                    };
                    let whole = a_whole && b_whole && *op != Op::Div;
                    // Lua's integers wrap, which bounds cannot follow.
                    if whole && (low.abs() >= 4e18 || high.abs() >= 4e18) {
                        return None;
                    }
                    let size = [a_low, a_high, b_low, b_high, low, high]
                        .iter()
                        .fold(0f64, |size, value| size.max(value.abs()));
                    let (low, high) = widened(low, high, size, whole);
                    let decimal = (a_decimal || b_decimal) && *op != Op::Div;
                    number(low, high, whole, decimal, a_nan || b_nan)
                }
                _ => compared(*op, a, b),
            }
        }
    }
}

fn widen(range: Range, size: f64) -> Range {
    match range {
        Range::Number {
            low,
            high,
            whole,
            decimal,
            nan,
        } => {
            let (low, high) = widened(low, high, size, whole);
            Range::Number {
                low,
                high,
                whole,
                decimal,
                nan,
            }
        }
        range => range,
    }
}

/// Whether `a op b` may be true and may be false, for values in these ranges.
fn compared(op: Op, a: Range, b: Range) -> Option<Range> {
    // `a < b` may be true if the least a is below the greatest b, and may be false
    // if the greatest a is at or above the least b.
    fn order<T: PartialOrd>(op: Op, a: (&T, &T), b: (&T, &T)) -> (bool, bool) {
        let ((a_low, a_high), (b_low, b_high)) = (a, b);
        let meet = a_low <= b_high && b_low <= a_high;
        match op {
            Op::Lt => (a_low < b_high, a_high >= b_low),
            Op::Le => (a_low <= b_high, a_high > b_low),
            Op::Gt => (a_high > b_low, a_low <= b_high),
            Op::Ge => (a_high >= b_low, a_low < b_high),
            Op::Eq => (meet, true),
            _ => (true, meet),
        }
    }
    let numeric = |range: &Range| matches!(range, Range::Number { .. });
    Some(match (&a, &b) {
        (
            Range::Number {
                low: a_low,
                high: a_high,
                decimal: a_decimal,
                nan: a_nan,
                ..
            },
            Range::Number {
                low: b_low,
                high: b_high,
                decimal: b_decimal,
                nan: b_nan,
                ..
            },
        ) => {
            let (can, cannot) = order(op, (a_low, a_high), (b_low, b_high));
            match (*a_nan || *b_nan, op) {
                (false, _) => Range::Truth(can, cannot),
                // A decimal and a float that is not a number are equal in hawk's Lua.
                (true, _) if *a_decimal || *b_decimal => Range::Truth(true, true),
                (true, Op::Ne) => Range::Truth(true, cannot),
                (true, _) => Range::Truth(can, true),
            }
        }
        (Range::Text(a_low, a_high), Range::Text(b_low, b_high)) => {
            let (can, cannot) = order(op, (a_low, a_high), (b_low, b_high));
            Range::Truth(can, cannot)
        }
        // A number is never equal to text, and Lua fails to order them.
        (Range::Text(..), other) | (other, Range::Text(..)) if numeric(other) => match op {
            Op::Eq => Range::Truth(false, true),
            Op::Ne => Range::Truth(true, false),
            _ => return None,
        },
        (Range::Truth(..), Range::Truth(..)) if matches!(op, Op::Eq | Op::Ne) => Range::Truth(true, true),
        _ => return None,
    })
}

/// Whether `expr`, the test of a `where`, is false for every row that `summary`
/// describes. Each column is held to its bounds and each operation widens them, as
/// rounding may, so that a run is never passed over when a row might pass.
pub fn excludes(expr: &Expr, summary: &dyn Summary, layout: &Layout) -> bool {
    matches!(range(expr, summary, layout), Some(Range::Truth(false, _)))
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

    struct Known(Vec<Option<Bounds>>);

    impl Summary for Known {
        fn bounds(&self, position: usize) -> Option<Bounds> {
            self.0.get(position).cloned().flatten()
        }
    }

    /// Bounds keep a row group whenever a row in them might pass, or might fail.
    #[test]
    fn excludes_only_what_no_row_can_pass() {
        let layout = Layout::named(["i", "d", "f", "s", "u"].map(String::from));
        let known = Known(vec![
            Some(Bounds::Int(10, 20)),
            Some(Bounds::Decimal(-525, 350, 2)),
            Some(Bounds::Float(1.0, 2.0)),
            Some(Bounds::Text(b"b".to_vec(), b"d".to_vec())),
            None,
        ]);
        let excludes = |body: &str| excludes(&parse(body, None, &[]).unwrap(), &known, &layout);
        for body in [
            "i > 20",
            "i < 10",
            "i == 21",
            "i * 2 > 40",
            "i - 30 > -10",
            "d < -5.26",
            "d > 3.51",
            "s < 'b'",
            "s > 'd'",
            "s == 'e'",
            "s == 3",
            "i > 15 and d > 4",
            "not (i >= 10)",
            "i / 2 > 10.01",
            "f > 2",
            "i > 20 or s > 'd'",
        ] {
            assert!(excludes(body), "{body}");
        }
        for body in [
            "i > 19",
            "i <= 10",
            "i == 15",
            "i ~= 15",
            "d <= -5.25",
            "d >= 3.5",
            "d == 0",
            "s >= 'd'",
            "s ~= 3",
            "u > 100",
            "s < 3",
            "f ~= 1",
            "not (f > 0)",
            "i / (i - 15) > 100",
            "d == f",
            "i > 20 or s == 'c'",
            "i * 9223372036854775807 > 0",
            "i",
            "i == i",
        ] {
            assert!(!excludes(body), "{body}");
        }
    }
}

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
use std::ops::Range as Span;
use std::sync::Arc;

use anyhow::Result;

use crate::decimal::{Decimal, MANTISSA, SCALE};
use crate::record::{Layout, Row};
use crate::scalar::{self, Scalar};
use crate::simd::{self, Join, Test, Work};
use crate::stage::{Batch, Bounds, Slice, Summary, NULL_CODE};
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

/// The names of the columns that `expr` reads, each once.
pub fn columns(expr: &Expr) -> Vec<String> {
    fn gather(expr: &Expr, names: &mut Vec<String>) {
        match expr {
            Expr::Column(name) if !names.contains(name) => names.push(name.clone()),
            Expr::Not(inner) | Expr::Negate(inner) => gather(inner, names),
            Expr::Binary(_, left, right) => {
                gather(left, names);
                gather(right, names);
            }
            _ => {}
        }
    }
    let mut names = Vec::new();
    gather(expr, &mut names);
    names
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

/// The values of an expression for some rows of a batch.
#[derive(Debug)]
pub enum Vector<'a> {
    Int(Cow<'a, [i64]>),
    Float(Cow<'a, [f64]>),
    /// Small decimals as their mantissas, with the scale they share.
    Decimal(Cow<'a, [i64]>, u8),
    Text(Vec<Cow<'a, str>>),
    /// Text as a code for each row and the text of each code; see `Coded`.
    Coded(Cow<'a, [u32]>, Arc<[&'a str]>),
    Bool(Cow<'a, [bool]>),
}

impl<'a> Vector<'a> {
    /// The vector as a column of a batch.
    pub fn slice(&self) -> Slice<'_> {
        match self {
            Vector::Int(values) => Slice::Int64(Cow::Borrowed(values)),
            Vector::Float(values) => Slice::Double(Cow::Borrowed(values)),
            Vector::Decimal(values, scale) => Slice::Decimal64(Cow::Borrowed(values), i64::from(*scale)),
            Vector::Text(values) => Slice::Other(Box::new(|row| Value::Str(Cow::Borrowed(&values[row])))),
            Vector::Coded(codes, words) => Slice::Other(Box::new(|row| match words.get(codes[row] as usize) {
                Some(word) => Value::Str(Cow::Borrowed(word)),
                None => Value::Null,
            })),
            Vector::Bool(values) => Slice::Other(Box::new(|row| Value::Bool(values[row]))),
        }
    }

    /// The value of one row.
    pub fn value(&self, row: usize) -> Value<'static> {
        match self {
            Vector::Int(values) => Value::Int(values[row]),
            Vector::Float(values) => Value::Float(values[row]),
            Vector::Decimal(values, scale) => Value::Scalar(Scalar::Decimal(Decimal::Small(values[row], *scale))),
            Vector::Text(values) => Value::Str(Cow::Owned(values[row].to_string())),
            Vector::Coded(codes, words) => match words.get(codes[row] as usize) {
                Some(word) => Value::Str(Cow::Owned(word.to_string())),
                None => Value::Null,
            },
            Vector::Bool(values) => Value::Bool(values[row]),
        }
    }

    fn len(&self) -> usize {
        match self {
            Vector::Int(values) | Vector::Decimal(values, _) => values.len(),
            Vector::Float(values) => values.len(),
            Vector::Text(values) => values.len(),
            Vector::Coded(codes, _) => codes.len(),
            Vector::Bool(values) => values.len(),
        }
    }

    /// The rows in `range`, borrowed.
    fn part(&self, range: Span<usize>) -> Vector<'_> {
        match self {
            Vector::Int(values) => Vector::Int(Cow::Borrowed(&values[range])),
            Vector::Float(values) => Vector::Float(Cow::Borrowed(&values[range])),
            Vector::Decimal(values, scale) => Vector::Decimal(Cow::Borrowed(&values[range]), *scale),
            Vector::Text(values) => Vector::Text(values[range].to_vec()),
            Vector::Coded(codes, words) => Vector::Coded(Cow::Borrowed(&codes[range]), words.clone()),
            Vector::Bool(values) => Vector::Bool(Cow::Borrowed(&values[range])),
        }
    }

    fn into_owned(self) -> Vector<'static> {
        match self {
            Vector::Int(values) => Vector::Int(Cow::Owned(values.into_owned())),
            Vector::Float(values) => Vector::Float(Cow::Owned(values.into_owned())),
            Vector::Decimal(values, scale) => Vector::Decimal(Cow::Owned(values.into_owned()), scale),
            Vector::Text(values) => {
                Vector::Text(values.into_iter().map(|text| Cow::Owned(text.into_owned())).collect())
            }
            coded @ Vector::Coded(..) => coded.decoded().into_owned(),
            Vector::Bool(values) => Vector::Bool(Cow::Owned(values.into_owned())),
        }
    }

    /// Coded text as text, and anything else as it is. A null code is "".
    fn decoded(self) -> Vector<'a> {
        match self {
            Vector::Coded(codes, words) => Vector::Text(
                codes
                    .iter()
                    .map(|code| Cow::Borrowed(words.get(*code as usize).copied().unwrap_or_default()))
                    .collect(),
            ),
            other => other,
        }
    }

    /// `self` followed by `more`, if they are of one kind.
    fn extend(self, more: Vector<'_>) -> Option<Vector<'static>> {
        let (this, more) = (self.decoded(), more.decoded());
        fn joined<T: Clone>(a: Cow<'_, [T]>, b: &[T]) -> Cow<'static, [T]> {
            let mut a = a.into_owned();
            a.extend_from_slice(b);
            Cow::Owned(a)
        }
        Some(match (this, more) {
            (Vector::Int(a), Vector::Int(b)) => Vector::Int(joined(a, &b)),
            (Vector::Float(a), Vector::Float(b)) => Vector::Float(joined(a, &b)),
            (Vector::Decimal(a, scale), Vector::Decimal(b, other)) if scale == other => {
                Vector::Decimal(joined(a, &b), scale)
            }
            (Vector::Bool(a), Vector::Bool(b)) => Vector::Bool(joined(a, &b)),
            (Vector::Text(a), Vector::Text(b)) => Vector::Text(
                a.into_iter()
                    .chain(b)
                    .map(|text| Cow::Owned(text.into_owned()))
                    .collect(),
            ),
            _ => return None,
        })
    }
}

/// The values of an expression for the rows of a batch, which rows are nil, and which
/// rows Lua must work out. Those rows hold a stand-in value, such as 0.
#[derive(Debug)]
pub struct Evaluated<'a> {
    pub vector: Vector<'a>,
    pub nulls: Option<Vec<bool>>,
    pub unsure: Option<Vec<bool>>,
}

impl Evaluated<'_> {
    fn sure(vector: Vector<'_>) -> Evaluated<'_> {
        Evaluated {
            vector,
            nulls: None,
            unsure: None,
        }
    }

    /// Whether Lua must work out `row`.
    pub fn is_unsure(&self, row: usize) -> bool {
        self.unsure.as_ref().is_some_and(|unsure| unsure[row])
    }

    /// Whether `row` is nil.
    pub fn is_null(&self, row: usize) -> bool {
        self.nulls.as_ref().is_some_and(|nulls| nulls[row])
    }

    /// The value of `row`, which must not be unsure.
    pub fn value(&self, row: usize) -> Value<'static> {
        match self.is_null(row) {
            true => Value::Null,
            false => self.vector.value(row),
        }
    }

    fn into_owned(self) -> Evaluated<'static> {
        Evaluated {
            vector: self.vector.into_owned(),
            nulls: self.nulls,
            unsure: self.unsure,
        }
    }
}

/// The rows unsure in either `a` or `b`.
fn either(a: Option<&[bool]>, b: Option<&[bool]>) -> Option<Vec<bool>> {
    match (a, b) {
        (None, None) => None,
        (Some(only), None) | (None, Some(only)) => Some(only.to_vec()),
        (Some(a), Some(b)) => Some(simd::joined(Join::Or, a, b)),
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

/// Puts each of `values`, the values of the rows of a column that have one, in its
/// row, with `T::default()` in a null row, and gives which rows are null.
fn spread<T: Copy + Default>(values: &[T], batch: &dyn Batch, position: usize) -> (Vec<T>, Vec<bool>) {
    let rows = batch.rows();
    let (mut spread, mut nulls) = (Vec::with_capacity(rows), Vec::with_capacity(rows));
    let mut next = values.iter();
    for row in 0..rows {
        let null = batch.is_null(position, row);
        spread.push(match null {
            true => T::default(),
            false => next.next().copied().unwrap_or_default(),
        });
        nulls.push(null);
    }
    (spread, nulls)
}

/// Each of `values` that is a small decimal, and in the place of any other a 0 that
/// is unsure.
fn smalls(values: impl Iterator<Item = i128>, unsure: &mut Option<Vec<bool>>, rows: usize) -> Vec<i64> {
    values
        .enumerate()
        .map(|(row, value)| match small(value) {
            Some(mantissa) => mantissa,
            None => {
                unsure.get_or_insert_with(|| vec![false; rows])[row] = true;
                0
            }
        })
        .collect()
}

/// The column called `name` as a vector, if its values are of a kind this module
/// works with. A null row is nil, and a decimal that is not small is unsure.
fn column<'a>(name: &str, batch: &'a dyn Batch, layout: &Layout) -> Result<Option<Evaluated<'a>>> {
    let Some(position) = layout.position(name) else {
        return Ok(None);
    };
    let rows = batch.rows();
    let scaled = |scale: i64| u8::try_from(scale).ok().filter(|scale| *scale <= SCALE);
    // A column with nulls is spread out to a value for every row.
    fn full<'a, T: Copy + Default>(
        values: Cow<'a, [T]>,
        batch: &dyn Batch,
        position: usize,
    ) -> (Cow<'a, [T]>, Option<Vec<bool>>) {
        match values.len() == batch.rows() {
            true => (values, None),
            false => {
                let (values, nulls) = spread(&values, batch, position);
                (Cow::Owned(values), Some(nulls))
            }
        }
    }
    let mut unsure = None;
    let (vector, nulls) = match batch.column(position)? {
        Slice::Int64(values) => {
            let (values, nulls) = full(values, batch, position);
            (Vector::Int(values), nulls)
        }
        Slice::Int32(values) => {
            let (values, nulls) = full(values, batch, position);
            (
                Vector::Int(values.iter().map(|value| i64::from(*value)).collect()),
                nulls,
            )
        }
        Slice::Double(values) => {
            let (values, nulls) = full(values, batch, position);
            (Vector::Float(values), nulls)
        }
        Slice::Decimal64(values, scale) => {
            let Some(scale) = scaled(scale) else {
                return Ok(None);
            };
            let (values, nulls) = full(values, batch, position);
            let values = match values.iter().all(|value| (-MANTISSA..=MANTISSA).contains(value)) {
                true => values,
                false => Cow::Owned(smalls(values.iter().map(|value| i128::from(*value)), &mut unsure, rows)),
            };
            (Vector::Decimal(values, scale), nulls)
        }
        Slice::Decimal32(values, scale) => {
            let Some(scale) = scaled(scale) else {
                return Ok(None);
            };
            let (values, nulls) = full(values, batch, position);
            (
                Vector::Decimal(values.iter().map(|value| i64::from(*value)).collect(), scale),
                nulls,
            )
        }
        Slice::Decimal128(values, scale) => {
            let Some(scale) = scaled(scale) else {
                return Ok(None);
            };
            let (values, nulls) = full(values, batch, position);
            let mantissas = smalls(values.iter().copied(), &mut unsure, rows);
            (Vector::Decimal(Cow::Owned(mantissas), scale), nulls)
        }
        Slice::Other(_) if let Some(coded) = batch.codes(position) => {
            let nulls = coded
                .codes
                .contains(&NULL_CODE)
                .then(|| coded.codes.iter().map(|code| *code == NULL_CODE).collect());
            (Vector::Coded(coded.codes, coded.words.into()), nulls)
        }
        Slice::Other(value) => {
            let mut texts = Vec::with_capacity(rows);
            let mut nulls = None;
            for row in 0..rows {
                match value(row) {
                    Value::Str(text) => texts.push(text),
                    Value::Null => {
                        nulls.get_or_insert_with(|| vec![false; rows])[row] = true;
                        texts.push(Cow::Borrowed(""));
                    }
                    _ => return Ok(None),
                }
            }
            (Vector::Text(texts), nulls)
        }
    };
    Ok(Some(Evaluated { vector, nulls, unsure }))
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

/// The text of `values` if every one is the same.
fn constant<'a>(values: &[Cow<'a, str>]) -> Option<Cow<'a, str>> {
    let first = values.first()?;
    values.iter().all(|value| value == first).then(|| first.clone())
}

/// `vector` borrowed, with coded text as text.
fn decoded<'s>(vector: &'s Vector<'_>) -> Vector<'s> {
    match vector {
        Vector::Coded(codes, words) => Vector::Coded(Cow::Borrowed(codes), words.clone()).decoded(),
        Vector::Text(texts) => Vector::Text(texts.clone()),
        Vector::Int(values) => Vector::Int(Cow::Borrowed(values)),
        Vector::Float(values) => Vector::Float(Cow::Borrowed(values)),
        Vector::Decimal(values, scale) => Vector::Decimal(Cow::Borrowed(values), *scale),
        Vector::Bool(values) => Vector::Bool(Cow::Borrowed(values)),
    }
}

fn compare(op: Op, left: &Vector<'_>, right: &Vector<'_>) -> Option<Vector<'static>> {
    // Coded text against text written in the program is compared once for each code.
    match (left, right) {
        (Vector::Coded(codes, words), Vector::Text(texts)) | (Vector::Text(texts), Vector::Coded(codes, words)) => {
            let text = constant(texts)?;
            let flip = matches!(left, Vector::Text(_));
            let truths: Vec<bool> = words
                .iter()
                .map(|word| {
                    let order = word.as_bytes().cmp(text.as_bytes());
                    holds(op, Some(if flip { order.reverse() } else { order }))
                })
                .collect();
            return Some(Vector::Bool(
                codes
                    .iter()
                    .map(|code| truths.get(*code as usize).copied().unwrap_or(false))
                    .collect(),
            ));
        }
        (Vector::Coded(..), _) | (_, Vector::Coded(..)) => {
            return compare(op, &decoded(left), &decoded(right));
        }
        _ => {}
    }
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
            return Vector::Bool(simd::wholes(test, &wide(a, up), &wide(b, down)).into());
        }
        zipped(
            &|row| Some((i128::from(a[row]) * up).cmp(&(i128::from(b[row]) * down))),
            a.len(),
        )
    };
    let flipped = |order: Option<Ordering>| order.map(Ordering::reverse);
    Some(match (left, right) {
        (Vector::Int(a), Vector::Int(b)) => Vector::Bool(simd::wholes(test, a, b).into()),
        (Vector::Float(a), Vector::Float(b)) => Vector::Bool(simd::floats(test, a, b).into()),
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
        (Vector::Bool(a), Vector::Bool(b)) if matches!(op, Op::Eq | Op::Ne) => Vector::Bool(
            a.iter()
                .zip(b.iter())
                .map(|(a, b)| (a == b) == (op == Op::Eq))
                .collect(),
        ),
        // A number is never equal to text, and Lua refuses to order them.
        (Vector::Text(values), Vector::Int(_) | Vector::Float(_) | Vector::Decimal(..))
        | (Vector::Int(_) | Vector::Float(_) | Vector::Decimal(..), Vector::Text(values))
            if matches!(op, Op::Eq | Op::Ne) =>
        {
            Vector::Bool(vec![op == Op::Ne; values.len()].into())
        }
        _ => return None,
    })
}

/// `left op right` for an arithmetic `op`. A decimal result that is not small is
/// unsure.
fn arithmetic(op: Op, left: &Vector<'_>, right: &Vector<'_>) -> Option<Evaluated<'static>> {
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
    let decimals = |a: &[i64], scale: u8, b: &[i64], other: u8| -> Option<Evaluated<'static>> {
        let rows = a.len();
        let pairs = a.iter().zip(b).map(|(a, b)| (i128::from(*a), i128::from(*b)));
        let (far, further) = (i128::from(simd::reach(a)), i128::from(simd::reach(b)));
        let limit = i128::from(MANTISSA);
        let mut unsure = None;
        let vector = match op {
            Op::Add | Op::Sub => {
                let wider = scale.max(other);
                let (up, down) = (power(wider - scale), power(wider - other));
                // Whole numbers do when no result can pass the largest mantissa.
                if far * up + further * down <= limit {
                    let work = if op == Op::Add { Work::Add } else { Work::Sub };
                    Vector::Decimal(simd::worked(work, &wide(a, up), &wide(b, down)).into(), wider)
                } else {
                    let sign = if op == Op::Add { 1 } else { -1 };
                    let mantissas = smalls(pairs.map(|(a, b)| a * up + sign * b * down), &mut unsure, rows);
                    Vector::Decimal(mantissas.into(), wider)
                }
            }
            Op::Mul if scale + other <= SCALE && far * further <= limit => {
                Vector::Decimal(simd::worked(Work::Mul, a, b).into(), scale + other)
            }
            Op::Mul if scale + other <= SCALE => Vector::Decimal(
                smalls(pairs.map(|(a, b)| a * b), &mut unsure, rows).into(),
                scale + other,
            ),
            _ => return None,
        };
        Some(Evaluated {
            vector,
            nulls: None,
            unsure,
        })
    };
    match (left, right) {
        (Vector::Int(a), Vector::Int(b)) if op != Op::Div => {
            Some(Evaluated::sure(Vector::Int(simd::worked(work, a, b).into())))
        }
        (Vector::Decimal(a, scale), Vector::Decimal(b, other)) => decimals(a, *scale, b, *other),
        (Vector::Decimal(a, scale), Vector::Int(b)) => decimals(a, *scale, b, 0),
        (Vector::Int(a), Vector::Decimal(b, scale)) => decimals(a, 0, b, *scale),
        (a, b) => {
            let (a, b) = (floats(a)?, floats(b)?);
            Some(Evaluated::sure(Vector::Float(simd::worked_floats(work, &a, &b).into())))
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

/// How many rows are worked out at a time, so that the vectors of the parts of an
/// expression stay in the processor's cache.
const CHUNK: usize = 4096;

/// The columns an expression reads, each for every row of a batch.
type Leaves<'e, 'a> = Vec<(&'e str, Evaluated<'a>)>;

/// Reads into `leaves` each column that `expr` reads, and gives whether every one is of
/// a kind this module works with.
fn gather<'e, 'a>(expr: &'e Expr, batch: &'a dyn Batch, layout: &Layout, leaves: &mut Leaves<'e, 'a>) -> Result<bool> {
    Ok(match expr {
        Expr::Column(name) => {
            if !leaves.iter().any(|(known, _)| known == name) {
                match column(name, batch, layout)? {
                    Some(column) => leaves.push((name.as_str(), column)),
                    None => return Ok(false),
                }
            }
            true
        }
        Expr::Int(_) | Expr::Float(_) | Expr::Text(_) => true,
        Expr::Not(inner) | Expr::Negate(inner) => gather(inner, batch, layout, leaves)?,
        Expr::Binary(_, left, right) => gather(left, batch, layout, leaves)? && gather(right, batch, layout, leaves)?,
    })
}

/// The values of `expr` for the rows `range` of the batch that `leaves` were read
/// from. `None` gives up.
///
/// A nil is worked out as in hawk's Lua: ordering it with anything is false, it is
/// equal only to nil, `not` makes it true, and `and` and `or` pass it on as Lua does.
/// Arithmetic on it fails, so such a row is left to Lua to fail on.
fn chunk<'s>(expr: &Expr, leaves: &'s Leaves<'_, '_>, range: Span<usize>) -> Option<Evaluated<'s>> {
    let rows = range.len();
    let part = |mask: &Option<Vec<bool>>, range: Span<usize>| mask.as_ref().map(|mask| mask[range].to_vec());
    Some(match expr {
        Expr::Column(name) => {
            let (_, leaf) = leaves.iter().find(|(known, _)| known == name)?;
            Evaluated {
                vector: leaf.vector.part(range.clone()),
                nulls: part(&leaf.nulls, range.clone()),
                unsure: part(&leaf.unsure, range),
            }
        }
        Expr::Int(value) => Evaluated::sure(Vector::Int(vec![*value; rows].into())),
        Expr::Float(value) => Evaluated::sure(Vector::Float(vec![*value; rows].into())),
        Expr::Text(text) => Evaluated::sure(Vector::Text(vec![Cow::Owned(text.clone()); rows])),
        Expr::Not(inner) => match chunk(inner, leaves, range)? {
            Evaluated {
                vector: Vector::Bool(values),
                nulls,
                unsure,
            } => Evaluated {
                vector: Vector::Bool(match &nulls {
                    None => values.iter().map(|value| !value).collect(),
                    Some(nulls) => values.iter().zip(nulls).map(|(value, null)| !value || *null).collect(),
                }),
                nulls: None,
                unsure,
            },
            _ => return None,
        },
        Expr::Negate(inner) => {
            let Evaluated { vector, nulls, unsure } = chunk(inner, leaves, range)?;
            let vector = match vector {
                Vector::Int(values) => Vector::Int(values.iter().map(|value| value.wrapping_neg()).collect()),
                Vector::Float(values) => Vector::Float(values.iter().map(|value| -value).collect()),
                Vector::Decimal(values, scale) => Vector::Decimal(values.iter().map(|value| -value).collect(), scale),
                _ => return None,
            };
            Evaluated {
                vector,
                nulls: None,
                unsure: either(unsure.as_deref(), nulls.as_deref()),
            }
        }
        Expr::Binary(op, left, right) => {
            let (a, b) = (chunk(left, leaves, range.clone())?, chunk(right, leaves, range)?);
            let unsure = either(a.unsure.as_deref(), b.unsure.as_deref());
            let (a_nulls, b_nulls) = (a.nulls, b.nulls);
            let (mut a, mut b) = (a.vector, b.vector);
            let nil = |nulls: &Option<Vec<bool>>, row: usize| nulls.as_ref().is_some_and(|nulls| nulls[row]);
            let result = match op {
                Op::And | Op::Or => match (&a, &b) {
                    (Vector::Bool(a), Vector::Bool(b)) if a_nulls.is_none() && b_nulls.is_none() => {
                        let join = if *op == Op::And { Join::And } else { Join::Or };
                        Evaluated::sure(Vector::Bool(simd::joined(join, a, b).into()))
                    }
                    // `a and b` is `a` if it is false or nil, and else `b`. `a or b` is
                    // `a` if it is true, and else `b`.
                    (Vector::Bool(a), Vector::Bool(b)) => {
                        let (mut values, mut nulls) = (Vec::with_capacity(rows), Vec::with_capacity(rows));
                        for row in 0..rows {
                            let keeps_a = match op {
                                Op::And => nil(&a_nulls, row) || !a[row],
                                _ => !nil(&a_nulls, row) && a[row],
                            };
                            match keeps_a {
                                true => {
                                    values.push(a[row]);
                                    nulls.push(nil(&a_nulls, row));
                                }
                                false => {
                                    values.push(b[row]);
                                    nulls.push(nil(&b_nulls, row));
                                }
                            }
                        }
                        Evaluated {
                            vector: Vector::Bool(values.into()),
                            nulls: Some(nulls),
                            unsure: None,
                        }
                    }
                    _ => return None,
                },
                Op::Add | Op::Sub | Op::Mul | Op::Div => {
                    // A float meets a decimal only as a number written in the program.
                    let written = |side: &Vector<'_>, other: &Vector<'_>, written: &Expr| match (side, other, written) {
                        (Vector::Float(_), Vector::Decimal(..), Expr::Float(float)) => Some(printed(*float)),
                        _ => None,
                    };
                    let decimal = |(mantissa, scale)| Vector::Decimal(vec![mantissa; rows].into(), scale);
                    match (written(&a, &b, left), written(&b, &a, right)) {
                        (Some(None), _) | (_, Some(None)) => return None,
                        (Some(Some(parts)), _) => a = decimal(parts),
                        (_, Some(Some(parts))) => b = decimal(parts),
                        _ => {}
                    }
                    let result = arithmetic(*op, &a, &b)?;
                    let failing = either(a_nulls.as_deref(), b_nulls.as_deref());
                    Evaluated {
                        vector: result.vector,
                        nulls: None,
                        unsure: either(result.unsure.as_deref(), failing.as_deref()),
                    }
                }
                _ => {
                    let mut compared = compare(*op, &a, &b)?;
                    if a_nulls.is_some() || b_nulls.is_some() {
                        let Vector::Bool(values) = &mut compared else {
                            unreachable!("a comparison gives truths");
                        };
                        let values = values.to_mut();
                        for (row, value) in values.iter_mut().enumerate() {
                            let (a_nil, b_nil) = (nil(&a_nulls, row), nil(&b_nulls, row));
                            if a_nil || b_nil {
                                *value = match op {
                                    Op::Eq => a_nil && b_nil,
                                    Op::Ne => !(a_nil && b_nil),
                                    _ => false,
                                };
                            }
                        }
                    }
                    Evaluated::sure(compared)
                }
            };
            Evaluated {
                unsure: either(unsure.as_deref(), result.unsure.as_deref()),
                nulls: result.nulls,
                vector: result.vector,
            }
        }
    })
}

/// Works out `work` for each `CHUNK` of `rows` rows, in order.
fn chunks<T>(rows: usize, work: impl Fn(Span<usize>) -> Option<T>) -> Option<Vec<T>> {
    (0..rows.div_ceil(CHUNK))
        .map(|chunk| work(chunk * CHUNK..rows.min((chunk + 1) * CHUNK)))
        .collect()
}

/// The values of `expr` for the rows of `batch`, whose columns `layout` names. `None`
/// gives up.
pub fn evaluate<'a>(expr: &Expr, batch: &'a dyn Batch, layout: &Layout) -> Result<Option<Evaluated<'a>>> {
    if let Expr::Column(name) = expr {
        return column(name, batch, layout);
    }
    let mut leaves = Vec::new();
    if !gather(expr, batch, layout, &mut leaves)? {
        return Ok(None);
    }
    let rows = batch.rows();
    let Some(parts) = chunks(rows, |range| chunk(expr, &leaves, range).map(Evaluated::into_owned)) else {
        return Ok(None);
    };
    let mut parts = parts.into_iter();
    let Some(first) = parts.next() else {
        return Ok(Some(Evaluated::sure(Vector::Int(Cow::Owned(Vec::new())))));
    };
    let (mut vector, mut nulls, mut unsure) = (first.vector, first.nulls, first.unsure);
    let mut done = vector.len();
    // `mask` followed by `more` for `length` more rows.
    let longer = |mask: &mut Option<Vec<bool>>, more: Option<Vec<bool>>, done: usize, length: usize| {
        if more.is_some() || mask.is_some() {
            let all = mask.get_or_insert_with(|| vec![false; done]);
            match more {
                Some(more) => all.extend(more),
                None => all.extend(std::iter::repeat_n(false, length)),
            }
        }
    };
    for part in parts {
        let length = part.vector.len();
        longer(&mut nulls, part.nulls, done, length);
        longer(&mut unsure, part.unsure, done, length);
        done += length;
        let Some(extended) = vector.extend(part.vector) else {
            return Ok(None);
        };
        vector = extended;
    }
    Ok(Some(Evaluated { vector, nulls, unsure }))
}

/// The rows of a batch that a test passes, and those whose test Lua must work out.
pub struct Choice {
    pub chosen: Vec<u32>,
    pub unsure: Vec<u32>,
}

/// The rows of `batch` for which `expr` is true as Lua has it, where only `false`
/// and nil are not. `None` gives up.
pub fn choose(expr: &Expr, batch: &dyn Batch, layout: &Layout) -> Result<Option<Choice>> {
    let mut leaves = Vec::new();
    if !gather(expr, batch, layout, &mut leaves)? {
        return Ok(None);
    }
    let parts = chunks(batch.rows(), |range| {
        let start = range.start as u32;
        let rows = range.len();
        let Evaluated { vector, nulls, unsure } = chunk(expr, &leaves, range)?;
        let truths: Cow<'_, [bool]> = match vector {
            Vector::Bool(values) => values,
            _ => Cow::Owned(vec![true; rows]),
        };
        // A nil is false as Lua has it.
        let truths = match nulls {
            None => truths,
            Some(nulls) => Cow::Owned(simd::joined(Join::AndNot, &truths, &nulls)),
        };
        let offset = |places: Vec<u32>| places.into_iter().map(|place| place + start).collect::<Vec<_>>();
        Some(match unsure {
            None => (offset(simd::chosen(&truths)), Vec::new()),
            Some(unsure) => (
                offset(simd::chosen(&simd::joined(Join::AndNot, &truths, &unsure))),
                offset(simd::chosen(&unsure)),
            ),
        })
    });
    let Some(parts) = parts else {
        return Ok(None);
    };
    let (chosen, unsure) =
        parts
            .into_iter()
            .fold((Vec::new(), Vec::new()), |(mut chosen, mut unsure), (more, less)| {
                chosen.extend(more);
                unsure.extend(less);
                (chosen, unsure)
            });
    Ok(Some(Choice { chosen, unsure }))
}

/// The value of `expr` for `row`, or `None` to leave the row to Lua. It gives what
/// `evaluate()` gives for a batch of that one row, without making one.
pub fn value(expr: &Expr, row: Row<'_>) -> Option<Value<'static>> {
    Some(match single(expr, row)? {
        One::Nil => Value::Null,
        One::Int(value) => Value::Int(value),
        One::Float(value) => Value::Float(value),
        One::Decimal(mantissa, scale) => Value::Scalar(Scalar::Decimal(Decimal::Small(mantissa, scale))),
        One::Text(text) => Value::Str(Cow::Owned(text.into_owned())),
        One::Bool(value) => Value::Bool(value),
    })
}

/// The value of an expression for one row, as `Vector` holds those of many.
#[derive(Debug, PartialEq)]
enum One<'a> {
    /// A null column. In a batch of one row it is an integer column with that row null,
    /// so it is ordered and compared as an integer would be before the null is applied.
    Nil,
    Int(i64),
    Float(f64),
    Decimal(i64, u8),
    Text(Cow<'a, str>),
    Bool(bool),
}

/// `value()` before it is made a `Value`.
fn single<'r>(expr: &Expr, row: Row<'r>) -> Option<One<'r>> {
    Some(match expr {
        Expr::Column(name) => {
            // A field that a row naming its own fields lacks is left to Lua, which reads a
            // global of that name in its place, e.g. `min` of `-v min=5`.
            let field = match row.layout.names_in_records() {
                true => row.record.field(name)?,
                false => row.record.get(row.layout.position(name)?),
            };
            match field.infer() {
                Value::Null => One::Nil,
                Value::Int(value) => One::Int(value),
                Value::Float(value) => One::Float(value),
                Value::Scalar(Scalar::Decimal(Decimal::Small(mantissa, scale))) if scale <= SCALE => {
                    One::Decimal(mantissa, scale)
                }
                Value::Str(text) => One::Text(text),
                _ => return None,
            }
        }
        Expr::Int(value) => One::Int(*value),
        Expr::Float(value) => One::Float(*value),
        Expr::Text(text) => One::Text(Cow::Owned(text.clone())),
        Expr::Not(inner) => match single(inner, row)? {
            One::Bool(value) => One::Bool(!value),
            _ => return None,
        },
        Expr::Negate(inner) => match single(inner, row)? {
            One::Int(value) => One::Int(value.wrapping_neg()),
            One::Float(value) => One::Float(-value),
            One::Decimal(mantissa, scale) => One::Decimal(-mantissa, scale),
            _ => return None,
        },
        Expr::Binary(op @ (Op::And | Op::Or), left, right) => match (single(left, row)?, single(right, row)?) {
            (One::Bool(a), One::Bool(b)) => One::Bool(if *op == Op::And { a && b } else { a || b }),
            _ => return None,
        },
        Expr::Binary(op @ (Op::Add | Op::Sub | Op::Mul | Op::Div), left, right) => {
            let (mut a, mut b) = (single(left, row)?, single(right, row)?);
            // A float meets a decimal only as a number written in the program.
            match (&a, &b, &**left, &**right) {
                (One::Float(_), One::Decimal(..), Expr::Float(float), _) => {
                    let (mantissa, scale) = printed(*float)?;
                    a = One::Decimal(mantissa, scale);
                }
                (One::Decimal(..), One::Float(_), _, Expr::Float(float)) => {
                    let (mantissa, scale) = printed(*float)?;
                    b = One::Decimal(mantissa, scale);
                }
                _ => {}
            }
            single_arithmetic(*op, a, b)?
        }
        Expr::Binary(op, left, right) => {
            let (a, b) = (single(left, row)?, single(right, row)?);
            let (a_nil, b_nil) = (a == One::Nil, b == One::Nil);
            let holds = single_compare(*op, &a, &b)?;
            One::Bool(match (a_nil || b_nil, op) {
                (false, _) => holds,
                (true, Op::Eq) => a_nil && b_nil,
                (true, Op::Ne) => !(a_nil && b_nil),
                (true, _) => false,
            })
        }
    })
}

/// `a op b` for an arithmetic `op`, as `arithmetic()` works it out. A nil fails in
/// Lua, and a decimal that is not small is left to Lua, so both give up.
fn single_arithmetic<'r>(op: Op, a: One<'r>, b: One<'r>) -> Option<One<'r>> {
    let decimal = |a: i64, scale: u8, b: i64, other: u8| -> Option<One<'r>> {
        let (a, b) = (i128::from(a), i128::from(b));
        match op {
            Op::Add | Op::Sub => {
                let wider = scale.max(other);
                let (a, b) = (a * power(wider - scale), b * power(wider - other));
                Some(One::Decimal(small(if op == Op::Add { a + b } else { a - b })?, wider))
            }
            Op::Mul if scale + other <= SCALE => Some(One::Decimal(small(a * b)?, scale + other)),
            _ => None,
        }
    };
    let float = |value: &One<'_>| match value {
        One::Int(value) => Some(*value as f64),
        One::Float(value) => Some(*value),
        _ => None,
    };
    match (&a, &b) {
        (One::Nil, _) | (_, One::Nil) => None,
        (One::Int(a), One::Int(b)) if op != Op::Div => Some(One::Int(match op {
            Op::Add => a.wrapping_add(*b),
            Op::Sub => a.wrapping_sub(*b),
            _ => a.wrapping_mul(*b),
        })),
        (One::Decimal(a, scale), One::Decimal(b, other)) => decimal(*a, *scale, *b, *other),
        (One::Decimal(a, scale), One::Int(b)) => decimal(*a, *scale, *b, 0),
        (One::Int(a), One::Decimal(b, scale)) => decimal(*a, 0, *b, *scale),
        _ => {
            let (a, b) = (float(&a)?, float(&b)?);
            Some(One::Float(match op {
                Op::Add => a + b,
                Op::Sub => a - b,
                Op::Mul => a * b,
                _ => a / b,
            }))
        }
    }
}

/// Whether `a op b` holds for a comparison `op`, as `compare()` works it out, before a
/// nil is applied. A nil is compared as the integer column it is in a batch.
fn single_compare(op: Op, a: &One<'_>, b: &One<'_>) -> Option<bool> {
    fn as_int<'s>(value: &'s One<'_>) -> One<'s> {
        match value {
            One::Nil => One::Int(0),
            One::Int(value) => One::Int(*value),
            One::Float(value) => One::Float(*value),
            One::Decimal(mantissa, scale) => One::Decimal(*mantissa, *scale),
            One::Text(text) => One::Text(Cow::Borrowed(text)),
            One::Bool(value) => One::Bool(*value),
        }
    }
    let order = match (as_int(a), as_int(b)) {
        (One::Int(a), One::Int(b)) => Some(a.cmp(&b)),
        (One::Float(a), One::Float(b)) => a.partial_cmp(&b),
        (One::Int(a), One::Float(b)) => int_float(a, b),
        (One::Float(a), One::Int(b)) => int_float(b, a).map(Ordering::reverse),
        (One::Decimal(a, scale), One::Decimal(b, other)) => Some(aligned(a, scale, b, other)),
        (One::Decimal(a, scale), One::Int(b)) => Some(aligned(a, scale, b, 0)),
        (One::Int(a), One::Decimal(b, scale)) => Some(aligned(a, 0, b, scale)),
        (One::Decimal(a, scale), One::Float(b)) => decimal_float(a, scale, b),
        (One::Float(a), One::Decimal(b, scale)) => decimal_float(b, scale, a).map(Ordering::reverse),
        (One::Text(a), One::Text(b)) => Some(a.as_bytes().cmp(b.as_bytes())),
        (One::Bool(a), One::Bool(b)) if matches!(op, Op::Eq | Op::Ne) => return Some((a == b) == (op == Op::Eq)),
        (One::Text(_), One::Int(_) | One::Float(_) | One::Decimal(..))
        | (One::Int(_) | One::Float(_) | One::Decimal(..), One::Text(_))
            if matches!(op, Op::Eq | Op::Ne) =>
        {
            return Some(op == Op::Ne)
        }
        _ => return None,
    };
    Some(holds(op, order))
}

/// Orders two decimal mantissas of these scales by value.
fn aligned(a: i64, scale: u8, b: i64, other: u8) -> Ordering {
    let wider = scale.max(other);
    (i128::from(a) * power(wider - scale)).cmp(&(i128::from(b) * power(wider - other)))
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

/// What `expr` can be for any row that `summary` describes, and whether it can be nil.
/// `values` is `None` when it is only ever nil.
struct Ranged {
    values: Option<Range>,
    nil: bool,
}

/// Whether a value in `ranged` may be true, and whether it may be false, where a nil
/// is neither. `None` if it may be another kind of value.
fn truth(ranged: &Ranged) -> Option<(bool, bool)> {
    match &ranged.values {
        None => Some((false, false)),
        Some(Range::Truth(can, cannot)) => Some((*can, *cannot)),
        Some(_) => None,
    }
}

/// `Ranged` for `expr`. `None` if that is not known, or if the row path could fail on
/// such a row, as Lua does on ordering a number and text, or on arithmetic with nil.
///
/// A nil is worked out as in `chunk()`.
fn ranged(expr: &Expr, summary: &dyn Summary, layout: &Layout) -> Option<Ranged> {
    let truths = |can: bool, cannot: bool, nil: bool| Ranged {
        values: Some(Range::Truth(can, cannot)),
        nil,
    };
    match expr {
        Expr::Column(name) => {
            let known = summary.column(layout.position(name)?)?;
            let values = match known.bounds {
                None => None,
                Some(bounds) => Some(bounded(bounds)?),
            };
            Some(Ranged {
                values,
                nil: known.nulls,
            })
        }
        Expr::Not(inner) => {
            let inner = ranged(inner, summary, layout)?;
            let (can, cannot) = truth(&inner)?;
            Some(truths(cannot || inner.nil, can, false))
        }
        Expr::Binary(op @ (Op::And | Op::Or), left, right) => {
            let (a, b) = (ranged(left, summary, layout)?, ranged(right, summary, layout)?);
            let ((a_can, a_cannot), (b_can, b_cannot)) = (truth(&a)?, truth(&b)?);
            Some(match op {
                // `a and b` is `a` if it is false or nil, and else `b`.
                Op::And => truths(
                    a_can && b_can,
                    a_cannot || (a_can && b_cannot),
                    a.nil || (a_can && b.nil),
                ),
                // `a or b` is `a` if it is true, and else `b`.
                _ => {
                    let passes = a_cannot || a.nil;
                    truths(a_can || (passes && b_can), passes && b_cannot, passes && b.nil)
                }
            })
        }
        Expr::Binary(op @ (Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge), left, right) => {
            let (a, b) = (ranged(left, summary, layout)?, ranged(right, summary, layout)?);
            let (mut can, mut cannot) = match (a.values, b.values) {
                (Some(a), Some(b)) => truth(&Ranged {
                    values: Some(compared(*op, a, b)?),
                    nil: false,
                })?,
                _ => (false, false),
            };
            if a.nil || b.nil {
                let both = a.nil && b.nil;
                match op {
                    Op::Eq => (can, cannot) = (can || both, true),
                    Op::Ne => (can, cannot) = (true, cannot || both),
                    _ => cannot = true,
                }
            }
            Some(truths(can, cannot, false))
        }
        _ => Some(Ranged {
            values: Some(range(expr, summary, layout)?),
            nil: false,
        }),
    }
}

/// The range of a column with these bounds.
fn bounded(bounds: Bounds) -> Option<Range> {
    let number = |low: f64, high: f64, whole: bool, decimal: bool, nan: bool| {
        (!low.is_nan() && !high.is_nan()).then_some(Range::Number {
            low,
            high,
            whole,
            decimal,
            nan,
        })
    };
    match bounds {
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
    }
}

/// What `expr` can be for any row that `summary` describes, where no part of it may be
/// nil. `None` as for `ranged()`.
fn range(expr: &Expr, summary: &dyn Summary, layout: &Layout) -> Option<Range> {
    // A part that may be nil fails arithmetic, and is only worked out by `ranged()`.
    let range = |expr: &Expr, summary: &dyn Summary, layout: &Layout| match ranged(expr, summary, layout)? {
        Ranged {
            values: Some(values),
            nil: false,
        } => Some(values),
        _ => None,
    };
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
        Expr::Column(_) | Expr::Not(_) => range(expr, summary, layout),
        Expr::Int(value) => number(*value as f64, *value as f64, true, false, false)
            .map(|range| widen(range, value.unsigned_abs() as f64)),
        Expr::Float(value) => number(*value, *value, false, false, false),
        Expr::Text(text) => Some(Range::Text(text.as_bytes().to_vec(), text.as_bytes().to_vec())),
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
                _ => range(expr, summary, layout),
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
    matches!(
        ranged(expr, summary, layout),
        Some(Ranged {
            values: None | Some(Range::Truth(false, _)),
            ..
        })
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Record;
    use crate::stage::{Known, Stage};

    /// One row as a batch, against which the tests check `value()`.
    struct OneRow<'a>(&'a dyn Record);

    impl Batch for OneRow<'_> {
        fn rows(&self) -> usize {
            1
        }

        /// A column of no values for a null.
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

        fn is_null(&self, position: usize, _row: usize) -> bool {
            self.0.get(position).infer() == Value::Null
        }

        fn push(&self, _row: usize, stage: &mut dyn Stage) -> Result<()> {
            stage.push(self.0)
        }

        fn visit(&self, _row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
            f(self.0)
        }
    }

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

    struct Columns(Vec<Option<Known>>);

    impl Summary for Columns {
        fn column(&self, position: usize) -> Option<Known> {
            self.0.get(position).cloned().flatten()
        }
    }

    /// Bounds keep a row group whenever a row in them might pass, or might fail.
    #[test]
    fn excludes_only_what_no_row_can_pass() {
        let layout = Layout::named(["i", "d", "f", "s", "u", "m", "z"].map(String::from));
        let known = |bounds: Bounds| {
            Some(Known {
                bounds: Some(bounds),
                nulls: false,
            })
        };
        let known = Columns(vec![
            known(Bounds::Int(10, 20)),
            known(Bounds::Decimal(-525, 350, 2)),
            known(Bounds::Float(1.0, 2.0)),
            known(Bounds::Text(b"b".to_vec(), b"d".to_vec())),
            None,
            Some(Known {
                bounds: Some(Bounds::Int(1, 5)),
                nulls: true,
            }),
            Some(Known {
                bounds: None,
                nulls: true,
            }),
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
            "m > 5",
            "m == 9",
            "z > 1",
            "z == 1",
            "z",
            "m > 5 or z == 1",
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
            "m ~= 3",
            "not (m > 5)",
            "m + 1 > 100",
            "z == z",
            "not z",
            "m == z",
            "z ~= 1",
            "not (m <= 5 or m > 0)",
        ] {
            assert!(!excludes(body), "{body}");
        }
    }

    /// `value()` gives what `evaluate()` gives for a batch of the same one row.
    #[test]
    fn one_row_is_worked_out_as_a_batch_of_one() {
        let layout = Layout::named(["a", "b"].map(String::from));
        let values = [
            "",
            "7",
            "-3",
            "0",
            "2.50",
            "0.1",
            "1e3",
            "-1.5e-2",
            "ann",
            "007",
            "9223372036854775807",
            "99999999999999999999",
            "123456789012345678.5",
        ];
        let bodies = [
            "a",
            "-a",
            "not a",
            "a + b",
            "a - b",
            "a * b",
            "a / b",
            "a * 1.5",
            "1.25 + a",
            "a + 0.1",
            "a == b",
            "a ~= b",
            "a < b",
            "a <= b",
            "a > b",
            "a >= b",
            "a == 'ann'",
            "a < 'b'",
            "a ~= 7",
            "a > 2 and b < 3",
            "a > 2 or b < 3",
            "not (a == b)",
            "a * 3 > b - 1",
            "(a + b) * 2",
            "a .. b",
        ];
        for body in bodies {
            let Some(expr) = parse(body, None, &[]) else {
                continue;
            };
            for a in values {
                for b in values {
                    let record = vec![Value::Text(Cow::Borrowed(a)), Value::Text(Cow::Borrowed(b))];
                    let record: Vec<Value<'_>> = record
                        .into_iter()
                        .map(|value| {
                            if value == Value::Text(Cow::Borrowed("")) {
                                Value::Null
                            } else {
                                value
                            }
                        })
                        .collect();
                    let row = Row {
                        layout: &layout,
                        record: &record,
                    };
                    let batch = evaluate(&expr, &OneRow(&record), &layout)
                        .ok()
                        .flatten()
                        .filter(|evaluated| !evaluated.is_unsure(0))
                        .map(|evaluated| evaluated.value(0));
                    // As text, so that a float that is not a number equals itself.
                    let (single, batch) = (format!("{:?}", value(&expr, row)), format!("{batch:?}"));
                    assert_eq!(single, batch, "{body} with a = {a:?}, b = {b:?}");
                }
            }
        }
    }
}

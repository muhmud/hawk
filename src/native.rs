//! Expressions of a row that hawk works out itself, a column at a time, where Lua would
//! be called once for each row.
//!
//! Glossary:
//!   body       the text of a lambda's expression, e.g. `price * qty > 100`
//!   native     an expression hawk can work out: columns, numbers, text, `true`,
//!              `false` and `nil` joined by `+ - * / // % ^ ..`, the comparisons,
//!              `and`, `or`, `not`, `#` and brackets, and the calls of `Function`
//!   function   one of Lua's own, e.g. `math.abs(qty)` or `name:lower()`, which is
//!              native only while the program has not replaced it; see `Function`
//!   local      a local of the program that a lambda reads, e.g. `lo` of `|id >= lo|`,
//!              which stands for the value it holds; see `Names`
//!   maker      a function of hawk's that makes a constant of the constant it is called
//!              with, e.g. `date("2024-03-01")` and `days(7)`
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

use crate::bits::Bits;
use crate::decimal::{Decimal, MANTISSA, SCALE};
use crate::record::{Layout, Row};
use crate::scalar::{self, Scalar};
use crate::simd::{self, Test, Work};
use crate::stage::{Batch, Bounds, Slice, Summary, NULL_CODE};
use crate::temporal;
use crate::value::Value;

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Column(String),
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
    Nil,
    /// A constant that is not a Lua value of its own, e.g. a date.
    Scalar(Scalar),
    /// A constant that the makers named here make in a lambda without a parameter. A
    /// column with one of those names hides the maker, e.g. a column `days` and
    /// `date("2024-03-01") - days(7)`, and such rows are left to Lua.
    Made(Box<Expr>, Vec<&'static str>),
    Not(Box<Expr>),
    Negate(Box<Expr>),
    Binary(Op, Box<Expr>, Box<Expr>),
    Call(Function, Vec<Expr>),
}

/// A function of Lua's that hawk works out itself, with what it is called with.
///
/// NOTE: a call is native only while the function is the one Lua's library made.
/// `RowFunction::native()` checks that with `replaced()`, and `gather()` and
/// `single()` give up where a column has the name of the library, e.g. `math`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Function {
    /// `#text`, which needs no library.
    Size,
    Abs,
    Floor,
    Ceil,
    Sqrt,
    Max,
    Min,
    Lower,
    Upper,
    Len,
    /// `string.sub(text, i, j)`, where `i` and `j` are written as integers.
    Sub,
}

impl Function {
    /// The library and name the function is found by, e.g. `("math", "abs")`.
    pub fn library(self) -> Option<(&'static str, &'static str)> {
        Some(match self {
            Function::Size => return None,
            Function::Abs => ("math", "abs"),
            Function::Floor => ("math", "floor"),
            Function::Ceil => ("math", "ceil"),
            Function::Sqrt => ("math", "sqrt"),
            Function::Max => ("math", "max"),
            Function::Min => ("math", "min"),
            Function::Lower => ("string", "lower"),
            Function::Upper => ("string", "upper"),
            Function::Len => ("string", "len"),
            Function::Sub => ("string", "sub"),
        })
    }

    fn named(library: &str, name: &str) -> Option<Function> {
        [
            Function::Abs,
            Function::Floor,
            Function::Ceil,
            Function::Sqrt,
            Function::Max,
            Function::Min,
            Function::Lower,
            Function::Upper,
            Function::Len,
            Function::Sub,
        ]
        .into_iter()
        .find(|function| function.library() == Some((library, name)))
    }

    /// Whether `arguments` are ones the function is worked out for.
    fn takes(self, arguments: &[Expr]) -> bool {
        match self {
            Function::Max | Function::Min => !arguments.is_empty(),
            Function::Sub => {
                matches!(arguments.len(), 2 | 3)
                    && arguments[1..].iter().all(|argument| matches!(argument, Expr::Int(_)))
            }
            _ => arguments.len() == 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Add,
    Sub,
    Mul,
    Div,
    /// `//`, which rounds down.
    IntDiv,
    Mod,
    Pow,
    Concat,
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
    /// How tightly the operator binds, as in Lua.
    fn priority(self) -> u8 {
        match self {
            Op::Or => 1,
            Op::And => 2,
            Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge => 3,
            Op::Concat => 9,
            Op::Add | Op::Sub => 10,
            Op::Mul | Op::Div | Op::IntDiv | Op::Mod => 11,
            Op::Pow => 14,
        }
    }

    /// The priority the right side is read with, which is lower for `..` and `^`,
    /// as they join from the right.
    fn right(self) -> u8 {
        match self {
            Op::Concat | Op::Pow => self.priority() - 1,
            _ => self.priority(),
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
    True,
    False,
    Nil,
    Hash,
    Open,
    Close,
    Dot,
    Colon,
    Comma,
    OpenIndex,
    CloseIndex,
}

/// The tokens of `body`, or `None` if it holds anything this module does not read.
fn tokens(body: &str) -> Option<Vec<Token>> {
    located(body).ok().map(|(tokens, _)| tokens)
}

/// The tokens of `body` and the byte each starts at, or the byte of the first thing
/// this module does not read.
fn located(body: &str) -> Result<(Vec<Token>, Vec<usize>), usize> {
    const KEYWORDS: [&str; 16] = [
        "break", "do", "else", "elseif", "end", "for", "function", "goto", "if", "in", "local", "repeat", "return",
        "then", "until", "while",
    ];
    let bytes = body.as_bytes();
    let mut tokens = Vec::new();
    let mut starts = Vec::new();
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
                    "true" => Token::True,
                    "false" => Token::False,
                    "nil" => Token::Nil,
                    name if KEYWORDS.contains(&name) => return Err(at),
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
                        return Err(at);
                    }
                    end += 1 + fraction;
                    whole = false;
                }
                if matches!(bytes.get(end), Some(b'e' | b'E')) {
                    let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
                    let exponent = digits(end + 1 + sign);
                    if exponent == 0 {
                        return Err(at);
                    }
                    end += 1 + sign + exponent;
                    whole = false;
                }
                // `0x10`, `1..2` and `12abc` are left to Lua.
                if matches!(bytes.get(end), Some(byte) if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.')) {
                    return Err(at);
                }
                let token = match whole {
                    true => Token::Int(body[at..end].parse().map_err(|_| at)?),
                    false => Token::Float(body[at..end].parse().map_err(|_| at)?),
                };
                (token, end - at)
            }
            b'"' | b'\'' => {
                let length = bytes[at + 1..].iter().position(|other| *other == byte).ok_or(at)?;
                let text = &body[at + 1..at + 1 + length];
                if text.contains(['\\', '\n']) {
                    return Err(at);
                }
                (Token::Text(text.to_string()), length + 2)
            }
            b'+' => (Token::Op(Op::Add), 1),
            b'-' if next != Some(b'-') => (Token::Op(Op::Sub), 1),
            b'*' => (Token::Op(Op::Mul), 1),
            b'/' if next != Some(b'/') => (Token::Op(Op::Div), 1),
            b'/' => (Token::Op(Op::IntDiv), 2),
            b'%' => (Token::Op(Op::Mod), 1),
            b'^' => (Token::Op(Op::Pow), 1),
            b'#' => (Token::Hash, 1),
            b',' => (Token::Comma, 1),
            b':' if next != Some(b':') => (Token::Colon, 1),
            b'.' if next == Some(b'.') && bytes.get(at + 2) != Some(&b'.') => (Token::Op(Op::Concat), 2),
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
            _ => return Err(at),
        };
        tokens.push(token);
        starts.push(at);
        at += length;
    }
    Ok((tokens, starts))
}

/// A maker; see the glossary.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Maker {
    Type(scalar::Kind),
    /// One of `temporal::UNITS`.
    Unit(&'static str, f64),
}

impl Maker {
    pub fn all() -> impl Iterator<Item = Maker> {
        let units = temporal::UNITS.iter().map(|(name, length)| Maker::Unit(name, *length));
        scalar::Kind::ALL.into_iter().map(Maker::Type).chain(units)
    }

    pub fn name(self) -> &'static str {
        match self {
            Maker::Type(kind) => kind.name(),
            Maker::Unit(name, _) => name,
        }
    }

    /// What the maker gives for `value`, or `None` if it fails.
    fn make(self, value: &Value<'_>) -> Option<Value<'static>> {
        match (self, value) {
            (Maker::Type(kind), value) => scalar::convert(kind, value).ok(),
            (Maker::Unit(_, length), Value::Int(count)) => {
                scalar::convert(scalar::Kind::Duration, &Value::Float(*count as f64 * length)).ok()
            }
            (Maker::Unit(_, length), Value::Float(count)) => {
                scalar::convert(scalar::Kind::Duration, &Value::Float(count * length)).ok()
            }
            _ => None,
        }
    }
}

/// The value of a constant that a maker or a scalar's arithmetic can take, and the
/// makers it comes from as `Expr::Made` names them.
fn known(expr: &Expr) -> Option<(Value<'static>, Vec<&'static str>)> {
    let value = match expr {
        Expr::Int(int) => Value::Int(*int),
        Expr::Float(float) => Value::Float(*float),
        Expr::Text(text) => Value::Str(text.clone().into()),
        Expr::Scalar(scalar) => Value::Scalar(scalar.clone()),
        Expr::Made(inner, makers) => return Some((known(inner)?.0, makers.clone())),
        _ => return None,
    };
    Some((value, Vec::new()))
}

/// The constant of `value`, which `makers` made. Two amounts of money may have no order,
/// so they are left to Lua.
fn constant_of(value: Value<'static>, makers: Vec<&'static str>) -> Option<Expr> {
    let constant = match value {
        Value::Int(int) => Expr::Int(int),
        Value::Float(float) if float.is_finite() => Expr::Float(float),
        Value::Scalar(scalar) if !matches!(scalar.kind(), scalar::Kind::Money | scalar::Kind::Enum) => {
            Expr::Scalar(scalar)
        }
        _ => return None,
    };
    Some(match makers.is_empty() {
        true => constant,
        false => Expr::Made(Box::new(constant), makers),
    })
}

/// `left op right` for two constants of which one is a scalar, as the operators of
/// `script::typed::Typed` work it out. `None` if that fails.
fn combined(op: Op, left: &Expr, right: &Expr) -> Option<Expr> {
    let ((a, mut makers), (b, others)) = (known(left)?, known(right)?);
    if !matches!(a, Value::Scalar(_)) && !matches!(b, Value::Scalar(_)) {
        return None;
    }
    makers.extend(others);
    constant_of(scalar::arithmetic(op.of_scalars()?, &a, &b).ok()?, makers)
}

/// A local of the program and the constant it stands for; see the glossary.
pub struct Local {
    pub name: String,
    pub value: Expr,
    /// Whether Lua compiles the value into the lambda as if it were written there, as it
    /// does for `local x <const> = 5`.
    pub written: bool,
}

/// What the names in a body are that are not columns.
#[derive(Clone, Copy, Default)]
pub struct Names<'a> {
    /// Names that are not columns whatever the row holds.
    pub reserved: &'a [&'a str],
    pub locals: &'a [Local],
    /// The makers that the program has not replaced.
    pub makers: &'a [Maker],
}

struct Parser<'a> {
    tokens: Vec<Token>,
    at: usize,
    /// The furthest token read, where a body that is not native stops being so.
    furthest: usize,
    /// The name of the lambda's parameter, of which a column is a field, e.g. `r` of
    /// `|r => r.qty * 2|`. Without one a name is a column.
    row: Option<&'a str>,
    names: Names<'a>,
    /// How many times a local that is not `Local::written` has been read.
    read: usize,
}

impl Parser<'_> {
    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.at).cloned();
        self.furthest = self.furthest.max(self.at);
        self.at += 1;
        token
    }

    fn local(&self, name: &str) -> Option<&Local> {
        self.names.locals.iter().find(|local| local.name == name)
    }

    /// The maker that `name` is, where it is called.
    fn maker(&self, name: &str) -> Option<Maker> {
        let called = matches!(self.tokens.get(self.at), Some(Token::Open | Token::Text(_)));
        let hidden = self.row == Some(name) || self.local(name).is_some();
        let mut makers = self.names.makers.iter().copied();
        makers.find(|maker| called && !hidden && maker.name() == name)
    }

    /// The constant that `maker` makes, from what it is called with.
    fn made(&mut self, maker: Maker) -> Option<Expr> {
        let furthest = self.furthest;
        let argument = match self.tokens.get(self.at).cloned() {
            Some(Token::Text(text)) => {
                self.at += 1;
                Some(Expr::Text(text))
            }
            _ => self
                .arguments()
                .filter(|arguments| arguments.len() == 1)
                .and_then(|mut arguments| arguments.pop()),
        };
        let made = argument.and_then(|argument| {
            let (value, mut makers) = known(&argument)?;
            if self.row.is_none() {
                makers.push(maker.name());
            }
            constant_of(maker.make(&value)?, makers)
        });
        if made.is_none() {
            // The call as a whole is what is not native.
            self.furthest = furthest;
        }
        made
    }

    fn expect(&mut self, token: Token) -> Option<()> {
        (self.next()? == token).then_some(())
    }

    /// The arguments of a call, from its `(` to its `)`.
    fn arguments(&mut self) -> Option<Vec<Expr>> {
        self.expect(Token::Open)?;
        let mut arguments = Vec::new();
        if self.tokens.get(self.at) == Some(&Token::Close) {
            self.at += 1;
            return Some(arguments);
        }
        loop {
            arguments.push(self.expr(0)?);
            match self.next()? {
                Token::Comma => {}
                Token::Close => return Some(arguments),
                _ => return None,
            }
        }
    }

    /// An expression of operators that bind more tightly than `limit`.
    fn expr(&mut self, limit: u8) -> Option<Expr> {
        let mut left = match self.next()? {
            Token::Not => Expr::Not(Box::new(self.expr(UNARY)?)),
            Token::Op(Op::Sub) => match self.expr(UNARY)? {
                Expr::Int(value) => Expr::Int(value.wrapping_neg()),
                Expr::Float(value) => Expr::Float(-value),
                other => combined(Op::Mul, &other, &Expr::Int(-1)).unwrap_or_else(|| Expr::Negate(Box::new(other))),
            },
            Token::Open => {
                let inner = self.expr(0)?;
                self.expect(Token::Close)?;
                inner
            }
            Token::Int(value) => Expr::Int(value),
            Token::Float(value) => Expr::Float(value),
            Token::Text(text) => Expr::Text(text),
            Token::True => Expr::Bool(true),
            Token::False => Expr::Bool(false),
            Token::Nil => Expr::Nil,
            Token::Hash => Expr::Call(Function::Size, vec![self.expr(UNARY)?]),
            Token::Name(name) if let Some(maker) = self.maker(&name) => self.made(maker)?,
            Token::Name(name)
                if self.row != Some(name.as_str())
                    && !self.names.reserved.contains(&name.as_str())
                    && self.local(&name).is_none()
                    && self.tokens.get(self.at) == Some(&Token::Dot) =>
            {
                self.at += 1;
                let Some(Token::Name(field)) = self.next() else {
                    return None;
                };
                let function = Function::named(&name, &field)?;
                let arguments = self.arguments()?;
                function.takes(&arguments).then_some(())?;
                Expr::Call(function, arguments)
            }
            Token::Name(name) if self.local(&name).is_some() => {
                let local = self.local(&name)?;
                let (value, written) = (local.value.clone(), local.written);
                self.read += usize::from(!written);
                value
            }
            Token::Name(name) => match self.row {
                None if self.names.reserved.contains(&name.as_str()) => return None,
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
        // `text:lower()` calls a function of the string library.
        while self.tokens.get(self.at) == Some(&Token::Colon) {
            self.at += 1;
            let Some(Token::Name(name)) = self.next() else {
                return None;
            };
            let function = Function::named("string", &name)?;
            let mut arguments = vec![left];
            arguments.extend(self.arguments()?);
            function.takes(&arguments).then_some(())?;
            left = Expr::Call(function, arguments);
        }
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
            let read = self.read;
            let right = self.expr(op.right())?;
            // NOTE: Lua compiles `x - k`, for a small integer constant `k`, as `x + -k`.
            // Only `k` of 0 gives a different result: 0.0, where `x` is the float -0.0.
            // A local that holds 0 is subtracted.
            let op = if op == Op::Sub && matches!(right, Expr::Int(0)) && self.read == read {
                Op::Add
            } else {
                op
            };
            left = folded(op, &left, &right)
                .or_else(|| combined(op, &left, &right))
                .unwrap_or_else(|| Expr::Binary(op, Box::new(left), Box::new(right)));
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
        // Two integers divide to a decimal as the program runs.
        (Op::Div, Expr::Int(_), Expr::Int(_)) => return None,
        (Op::Div, a, b) => Expr::Float(float(a)? / float(b)?),
        // Lua leaves a division by zero, and a float that is 0 or not a number, to be
        // worked out as the program runs.
        (Op::IntDiv | Op::Mod, Expr::Int(a), Expr::Int(b)) if *b != 0 => Expr::Int(whole(op, *a, *b)),
        (Op::IntDiv | Op::Mod | Op::Pow, a, b) => {
            let (a, b) = (float(a)?, float(b)?);
            if b == 0.0 && op != Op::Pow {
                return None;
            }
            let worked = fractional(op, a, b);
            if worked.is_nan() || worked == 0.0 {
                return None;
            }
            Expr::Float(worked)
        }
        _ => return None,
    })
}

/// `a // b` or `a % b` for integers, as Lua works them out, where `b` is not 0. The
/// quotient rounds down, and the remainder has the sign of `b`.
fn whole(op: Op, a: i64, b: i64) -> i64 {
    match (op, b) {
        (Op::IntDiv, -1) => a.wrapping_neg(),
        (_, -1) => 0,
        (Op::IntDiv, _) => a / b - i64::from((a ^ b) < 0 && a % b != 0),
        _ => {
            let remainder = a % b;
            match remainder != 0 && (remainder ^ b) < 0 {
                true => remainder + b,
                false => remainder,
            }
        }
    }
}

/// `a // b`, `a % b` or `a ^ b` for floats, as Lua works them out.
fn fractional(op: Op, a: f64, b: f64) -> f64 {
    match op {
        Op::IntDiv => (a / b).floor(),
        Op::Mod => {
            let remainder = a % b;
            // NOTE: as `luai_nummod` in `llimits.h`, which adds `b` when the remainder
            // and `b` have opposite signs.
            match (remainder > 0.0 && b < 0.0) || (remainder < 0.0 && b > 0.0) {
                true => remainder + b,
                false => remainder,
            }
        }
        _ if b == 2.0 => a * a,
        _ => a.powf(b),
    }
}

impl Op {
    /// The operation on scalars that this is, for those that `scalar::arithmetic()` takes.
    fn of_scalars(self) -> Option<scalar::Op> {
        Some(match self {
            Op::Add => scalar::Op::Add,
            Op::Sub => scalar::Op::Sub,
            Op::Mul => scalar::Op::Mul,
            Op::Div => scalar::Op::Div,
            _ => return None,
        })
    }

    fn symbol(self) -> &'static str {
        match self {
            Op::Add => "+",
            Op::Sub => "-",
            Op::Mul => "*",
            Op::Div => "/",
            Op::IntDiv => "//",
            Op::Mod => "%",
            Op::Pow => "^",
            Op::Concat => "..",
            Op::Eq => "==",
            Op::Ne => "~=",
            Op::Lt => "<",
            Op::Le => "<=",
            Op::Gt => ">",
            Op::Ge => ">=",
            Op::And => "and",
            Op::Or => "or",
        }
    }
}

impl std::fmt::Display for Expr {
    /// The expression as a lambda's body writes it, with brackets only where Lua needs
    /// them. `parse()` reads it back as the same expression unless it holds a scalar,
    /// which is written as a call of its type, e.g. `date("2024-03-01")`.
    ///
    /// NOTE: `store::Indexed::stored_name()` tells one index's test from another by this
    /// text.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn write(expr: &Expr, least: u8, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match expr {
                Expr::Column(name) => out.write_str(name),
                Expr::Int(int) if *int < 0 && least > UNARY => write!(out, "({int})"),
                Expr::Int(int) => write!(out, "{int}"),
                Expr::Float(float) if float.is_sign_negative() && least > UNARY => write!(out, "({float:?})"),
                Expr::Float(float) => write!(out, "{float:?}"),
                Expr::Text(text) => write!(out, "{text:?}"),
                Expr::Bool(bool) => write!(out, "{bool}"),
                Expr::Nil => out.write_str("nil"),
                Expr::Scalar(scalar) => write!(out, "{}(\"{scalar}\")", scalar.kind().name()),
                Expr::Made(inner, _) => write(inner, least, out),
                Expr::Not(inner) | Expr::Negate(inner) => {
                    let open = least > UNARY;
                    out.write_str(if open { "(" } else { "" })?;
                    out.write_str(if matches!(expr, Expr::Not(_)) { "not " } else { "-" })?;
                    // `--` starts a comment.
                    let negative = match &**inner {
                        Expr::Negate(_) => true,
                        Expr::Int(int) => *int < 0,
                        Expr::Float(float) => float.is_sign_negative(),
                        _ => false,
                    };
                    write(inner, if negative { UNARY + 1 } else { UNARY }, out)?;
                    out.write_str(if open { ")" } else { "" })
                }
                Expr::Binary(op, left, right) => {
                    let open = least > op.priority();
                    out.write_str(if open { "(" } else { "" })?;
                    // A side that binds as loosely as `op` is bracketed on the side `op`
                    // does not join from, e.g. `a - (b - c)` and `(a .. b) .. c`.
                    let (left_least, right_least) = match op.right() < op.priority() {
                        true => (op.priority() + 1, op.priority()),
                        false => (op.priority(), op.priority() + 1),
                    };
                    write(left, left_least, out)?;
                    write!(out, " {} ", op.symbol())?;
                    write(right, right_least, out)?;
                    out.write_str(if open { ")" } else { "" })
                }
                Expr::Call(Function::Size, arguments) => {
                    out.write_str("#")?;
                    write(&arguments[0], UNARY + 1, out)
                }
                Expr::Call(function, arguments) => {
                    let (library, name) = function.library().expect("only Size has no library");
                    write!(out, "{library}.{name}(")?;
                    for (at, argument) in arguments.iter().enumerate() {
                        out.write_str(if at == 0 { "" } else { ", " })?;
                        write(argument, 0, out)?;
                    }
                    out.write_str(")")
                }
            }
        }
        write(self, 0, formatter)
    }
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
            Expr::Call(_, arguments) => arguments.iter().for_each(|argument| gather(argument, names)),
            _ => {}
        }
    }
    let mut names = Vec::new();
    gather(expr, &mut names);
    names
}

/// The functions that `expr` calls, each once.
pub fn functions(expr: &Expr) -> Vec<Function> {
    fn gather(expr: &Expr, found: &mut Vec<Function>) {
        match expr {
            Expr::Not(inner) | Expr::Negate(inner) => gather(inner, found),
            Expr::Binary(_, left, right) => {
                gather(left, found);
                gather(right, found);
            }
            Expr::Call(function, arguments) => {
                if !found.contains(function) {
                    found.push(*function);
                }
                arguments.iter().for_each(|argument| gather(argument, found));
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    gather(expr, &mut found);
    found
}

/// The expression that `body` writes, if it is native. `row` is the name of the
/// lambda's parameter where a column is written as a field of it, and `reserved` are
/// names that are never columns.
pub fn parse(body: &str, row: Option<&str>, reserved: &[&str]) -> Option<Expr> {
    let names = Names {
        reserved,
        ..Names::default()
    };
    parse_with(body, row, names)
}

/// As `parse()`, with every name that is not a column.
pub fn parse_with(body: &str, row: Option<&str>, names: Names<'_>) -> Option<Expr> {
    let mut parser = Parser {
        tokens: tokens(body)?,
        at: 0,
        furthest: 0,
        row,
        names,
        read: 0,
    };
    let expr = parser.expr(0)?;
    (parser.at == parser.tokens.len()).then_some(expr)
}

/// The columns that a condition of two rows compares for equality in the parts it joins
/// by `and`, as the column of `left`'s row and of `right`'s, e.g. `[("customer_id", "id")]`
/// for `o.customer_id == c.id and o.at >= c.since` with `o` and `c`. A part counts only
/// if it is a field of one row `==` a field of the other, and a body with an `or` outside
/// brackets has none.
pub fn paired_columns(body: &str, left: &str, right: &str) -> Vec<(String, String)> {
    let Some(tokens) = tokens(body) else {
        return Vec::new();
    };
    let mut parts = vec![Vec::new()];
    let mut depth = 0usize;
    for token in &tokens {
        match token {
            Token::Open | Token::OpenIndex => depth += 1,
            Token::Close | Token::CloseIndex => depth = depth.saturating_sub(1),
            Token::Op(Op::Or) if depth == 0 => return Vec::new(),
            Token::Op(Op::And) if depth == 0 => {
                parts.push(Vec::new());
                continue;
            }
            _ => {}
        }
        if let Some(part) = parts.last_mut() {
            part.push(token);
        }
    }
    // The row and the field that `tokens` name, as `o.id` or `o["id"]`.
    let field = |tokens: &[&Token]| -> Option<(String, String)> {
        match tokens {
            [Token::Name(row), Token::Dot, Token::Name(field)] => Some((row.clone(), field.clone())),
            [Token::Name(row), Token::OpenIndex, Token::Text(field), Token::CloseIndex] => {
                Some((row.clone(), field.clone()))
            }
            _ => None,
        }
    };
    let mut paired = Vec::new();
    for part in parts {
        let Some(at) = part.iter().position(|token| **token == Token::Op(Op::Eq)) else {
            continue;
        };
        let (Some(a), Some(b)) = (field(&part[..at]), field(&part[at + 1..])) else {
            continue;
        };
        match (a.0.as_str(), b.0.as_str()) {
            (l, r) if l == left && r == right && l != r => paired.push((a.1, b.1)),
            (r, l) if l == left && r == right && l != r => paired.push((b.1, a.1)),
            _ => {}
        }
    }
    paired
}

/// Whether `--explain` asks for the lambdas that Lua runs to be named.
pub static EXPLAIN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The part of `body` from where `parse_with()` stops reading it as native, e.g. `f(a)`
/// of `a > 1 and f(a)`, or `None` if it is native.
pub fn unread<'b>(body: &'b str, row: Option<&str>, names: Names<'_>) -> Option<&'b str> {
    let (tokens, starts) = match located(body) {
        Ok(located) => located,
        Err(at) => return Some(&body[at..]),
    };
    let mut parser = Parser {
        tokens,
        at: 0,
        furthest: 0,
        row,
        names,
        read: 0,
    };
    let stop = match parser.expr(0) {
        Some(_) if parser.at == parser.tokens.len() => return None,
        Some(_) => parser.at,
        None => parser.furthest,
    };
    let start = starts.get(stop).or(starts.last()).copied().unwrap_or(0);
    Some(body[start..].trim())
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
    Bool(Bits),
    /// Scalars of kinds that are `scalar::Kind::self_ordered()`.
    Scalar(Cow<'a, [Scalar]>),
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
            Vector::Bool(values) => Slice::Other(Box::new(|row| Value::Bool(values.get(row)))),
            Vector::Scalar(values) => Slice::Other(Box::new(|row| Value::Scalar(values[row].clone()))),
        }
    }

    /// The value of one row.
    pub fn value(&self, row: usize) -> Value<'static> {
        match self {
            Vector::Int(values) => Value::Int(values[row]),
            Vector::Float(values) => Value::Float(values[row]),
            Vector::Decimal(values, scale) => {
                Value::Scalar(Scalar::Decimal(Decimal::fit(values[row].into(), (*scale).into())))
            }
            Vector::Text(values) => Value::Str(Cow::Owned(values[row].to_string())),
            Vector::Coded(codes, words) => match words.get(codes[row] as usize) {
                Some(word) => Value::Str(Cow::Owned(word.to_string())),
                None => Value::Null,
            },
            Vector::Bool(values) => Value::Bool(values.get(row)),
            Vector::Scalar(values) => Value::Scalar(values[row].clone()),
        }
    }

    fn len(&self) -> usize {
        match self {
            Vector::Int(values) | Vector::Decimal(values, _) => values.len(),
            Vector::Float(values) => values.len(),
            Vector::Text(values) => values.len(),
            Vector::Coded(codes, _) => codes.len(),
            Vector::Bool(values) => values.len(),
            Vector::Scalar(values) => values.len(),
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
            Vector::Bool(values) => Vector::Bool(values.part(range)),
            Vector::Scalar(values) => Vector::Scalar(Cow::Borrowed(&values[range])),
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
            Vector::Bool(values) => Vector::Bool(values),
            Vector::Scalar(values) => Vector::Scalar(Cow::Owned(values.into_owned())),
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
            (Vector::Scalar(a), Vector::Scalar(b)) => Vector::Scalar(joined(a, &b)),
            (Vector::Decimal(a, scale), Vector::Decimal(b, other)) if scale == other => {
                Vector::Decimal(joined(a, &b), scale)
            }
            (Vector::Bool(mut a), Vector::Bool(b)) => {
                a.extend(&b);
                Vector::Bool(a)
            }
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
    pub nulls: Option<Bits>,
    pub unsure: Option<Bits>,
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
        self.unsure.as_ref().is_some_and(|unsure| unsure.get(row))
    }

    /// Whether `row` is nil.
    pub fn is_null(&self, row: usize) -> bool {
        self.nulls.as_ref().is_some_and(|nulls| nulls.get(row))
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
fn either(a: Option<&Bits>, b: Option<&Bits>) -> Option<Bits> {
    match (a, b) {
        (None, None) => None,
        (Some(only), None) | (None, Some(only)) => Some(only.clone()),
        (Some(a), Some(b)) => Some(a.or(b)),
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
fn spread<T: Copy + Default>(values: &[T], batch: &dyn Batch, position: usize) -> (Vec<T>, Bits) {
    let rows = batch.rows();
    let nulls = batch
        .nulls(position)
        .unwrap_or_else(|| Bits::of(rows, |row| batch.is_null(position, row)));
    let mut next = values.iter();
    let spread = (0..rows)
        .map(|row| match nulls.get(row) {
            true => T::default(),
            false => next.next().copied().unwrap_or_default(),
        })
        .collect();
    (spread, nulls)
}

/// Each of `values` that is a small decimal, and in the place of any other a 0 that
/// is unsure.
fn smalls(values: impl Iterator<Item = i128>, unsure: &mut Option<Bits>, rows: usize) -> Vec<i64> {
    values
        .enumerate()
        .map(|(row, value)| match small(value) {
            Some(mantissa) => mantissa,
            None => {
                unsure.get_or_insert_with(|| Bits::zeros(rows)).set(row);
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
    ) -> (Cow<'a, [T]>, Option<Bits>) {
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
            let codes = &coded.codes;
            let nulls = codes
                .contains(&NULL_CODE)
                .then(|| Bits::of(codes.len(), |row| codes[row] == NULL_CODE));
            (Vector::Coded(coded.codes, coded.words.into()), nulls)
        }
        Slice::Other(value) => {
            let mut texts = Vec::with_capacity(rows);
            let mut nulls = None;
            for row in 0..rows {
                match value(row) {
                    Value::Str(text) => texts.push(text),
                    Value::Null => {
                        nulls.get_or_insert_with(|| Bits::zeros(rows)).set(row);
                        texts.push(Cow::Borrowed(""));
                    }
                    Value::Scalar(first) if texts.len() == nulls.as_ref().map_or(0, Bits::count) => {
                        let Some((values, nulls)) = scalars(&*value, &first, rows) else {
                            return Ok(None);
                        };
                        return Ok(Some(Evaluated {
                            vector: Vector::Scalar(Cow::Owned(values)),
                            nulls,
                            unsure,
                        }));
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
        Vector::Bool(values) => Vector::Bool(values.clone()),
        Vector::Scalar(values) => Vector::Scalar(Cow::Borrowed(values)),
    }
}

/// The values of a column of scalars and which are null, where `value` gives that of a
/// row and `first` is the first that is not null. A null holds `first`. `None` if one is
/// not a scalar of a kind that `Vector::Scalar` holds.
fn scalars<'a>(value: &dyn Fn(usize) -> Value<'a>, first: &Scalar, rows: usize) -> Option<(Vec<Scalar>, Option<Bits>)> {
    let mut nulls = None;
    let values = (0..rows)
        .map(|row| match value(row) {
            Value::Scalar(scalar) if scalar.kind().self_ordered() => Some(scalar),
            Value::Null => {
                nulls.get_or_insert_with(|| Bits::zeros(rows)).set(row);
                Some(first.clone())
            }
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some((values, nulls))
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
            return Some(Vector::Bool(Bits::of(codes.len(), |row| {
                truths.get(codes[row] as usize).copied().unwrap_or(false)
            })));
        }
        (Vector::Coded(..), _) | (_, Vector::Coded(..)) => {
            return compare(op, &decoded(left), &decoded(right));
        }
        _ => {}
    }
    let zipped = |order: &dyn Fn(usize) -> Option<Ordering>, rows: usize| {
        Vector::Bool(Bits::of(rows, |row| holds(op, order(row))))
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
        (Vector::Scalar(a), Vector::Scalar(b)) => {
            let orders = a
                .iter()
                .zip(b.iter())
                .map(|(a, b)| scalar::order(a, b))
                .collect::<Option<Vec<_>>>()?;
            zipped(&|row| Some(orders[row]), orders.len())
        }
        (Vector::Bool(a), Vector::Bool(b)) if op == Op::Eq => Vector::Bool(a.xor(b).not()),
        (Vector::Bool(a), Vector::Bool(b)) if op == Op::Ne => Vector::Bool(a.xor(b)),
        (Vector::Bool(_), Vector::Scalar(_)) | (Vector::Scalar(_), Vector::Bool(_)) => return None,
        // A boolean is equal only to a boolean.
        (Vector::Bool(_), other) | (other, Vector::Bool(_)) if matches!(op, Op::Eq | Op::Ne) => {
            Vector::Bool(match op {
                Op::Ne => Bits::ones(other.len()),
                _ => Bits::zeros(other.len()),
            })
        }
        // A number is never equal to text, and Lua refuses to order them.
        (Vector::Text(values), Vector::Int(_) | Vector::Float(_) | Vector::Decimal(..))
        | (Vector::Int(_) | Vector::Float(_) | Vector::Decimal(..), Vector::Text(values))
            if matches!(op, Op::Eq | Op::Ne) =>
        {
            Vector::Bool(match op {
                Op::Ne => Bits::ones(values.len()),
                _ => Bits::zeros(values.len()),
            })
        }
        _ => return None,
    })
}

/// `left op right` where a side is scalars, e.g. dates and a duration. `None` if a row
/// fails, or if the results are not of one kind that a vector holds.
fn shifted(op: Op, left: &Vector<'_>, right: &Vector<'_>) -> Option<Vector<'static>> {
    let op = op.of_scalars()?;
    let results = (0..left.len())
        .map(|row| scalar::arithmetic(op, &left.value(row), &right.value(row)).ok())
        .collect::<Option<Vec<_>>>()?;
    if let Some(Value::Float(_)) = results.first() {
        let floats = results.iter().map(|value| match value {
            Value::Float(float) => Some(*float),
            _ => None,
        });
        return Some(Vector::Float(floats.collect::<Option<Vec<_>>>()?.into()));
    }
    let scalars = results.into_iter().map(|value| match value {
        Value::Scalar(scalar) if scalar.kind().self_ordered() => Some(scalar),
        _ => None,
    });
    Some(Vector::Scalar(scalars.collect::<Option<Vec<_>>>()?.into()))
}

/// `left op right` for an arithmetic `op`. A decimal result that is not small is
/// unsure.
fn arithmetic(op: Op, left: &Vector<'_>, right: &Vector<'_>) -> Option<Evaluated<'static>> {
    if matches!(left, Vector::Scalar(_)) || matches!(right, Vector::Scalar(_)) {
        return shifted(op, left, right).map(Evaluated::sure);
    }
    if matches!(op, Op::IntDiv | Op::Mod | Op::Pow) {
        return rounded(op, left, right);
    }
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
        // Two integers divide to a decimal, which Lua works out.
        (Vector::Int(_), Vector::Int(_)) => None,
        (Vector::Decimal(a, scale), Vector::Decimal(b, other)) => decimals(a, *scale, b, *other),
        (Vector::Decimal(a, scale), Vector::Int(b)) => decimals(a, *scale, b, 0),
        (Vector::Int(a), Vector::Decimal(b, scale)) => decimals(a, 0, b, *scale),
        (a, b) => {
            let (a, b) = (floats(a)?, floats(b)?);
            Some(Evaluated::sure(Vector::Float(simd::worked_floats(work, &a, &b).into())))
        }
    }
}

/// `left op right` for `//`, `%` or `^`. An integer divided by 0 fails in Lua, so its
/// row is unsure.
fn rounded(op: Op, left: &Vector<'_>, right: &Vector<'_>) -> Option<Evaluated<'static>> {
    match (left, right) {
        (Vector::Int(a), Vector::Int(b)) if op != Op::Pow => {
            let zeros = b.contains(&0).then(|| Bits::of(b.len(), |row| b[row] == 0));
            let values = a
                .iter()
                .zip(b.iter())
                .map(|(a, b)| if *b == 0 { 0 } else { whole(op, *a, *b) })
                .collect();
            Some(Evaluated {
                vector: Vector::Int(Cow::Owned(values)),
                nulls: None,
                unsure: zeros,
            })
        }
        (a, b) => {
            let float = |values: &Vector<'_>, row: usize| match values {
                Vector::Int(values) => Some(values[row] as f64),
                Vector::Float(values) => Some(values[row]),
                _ => None,
            };
            matches!(a, Vector::Int(_) | Vector::Float(_)).then_some(())?;
            matches!(b, Vector::Int(_) | Vector::Float(_)).then_some(())?;
            let values = (0..a.len())
                .map(|row| fractional(op, float(a, row).unwrap_or(0.0), float(b, row).unwrap_or(0.0)))
                .collect();
            Some(Evaluated::sure(Vector::Float(Cow::Owned(values))))
        }
    }
}

/// The rows of `evaluated` that Lua takes as true: all but nil and `false`.
fn truthy(evaluated: &Evaluated<'_>, rows: usize) -> Bits {
    let truths = match &evaluated.vector {
        Vector::Bool(values) => values.clone(),
        _ => Bits::ones(rows),
    };
    match &evaluated.nulls {
        None => truths,
        Some(nulls) => truths.and_not(nulls),
    }
}

/// `a` in the rows of `take` and `b` in the rest, if they are of one kind. A side
/// that is nil in every row takes the kind of the other.
fn picked(take: &Bits, a: Evaluated<'_>, b: Evaluated<'_>, rows: usize) -> Option<Evaluated<'static>> {
    let nil = |side: &Evaluated<'_>| side.nulls.clone().unwrap_or_else(|| Bits::zeros(rows));
    let all_nil = |side: &Evaluated<'_>| side.nulls.as_ref().is_some_and(|nulls| nulls.count() == rows);
    let (a_nil, b_nil) = (nil(&a), nil(&b));
    let unsure = either(a.unsure.as_ref(), b.unsure.as_ref());
    let nulls = (a.nulls.is_some() || b.nulls.is_some()).then(|| Bits::select(take, &a_nil, &b_nil));
    let vector = match (all_nil(&a), all_nil(&b)) {
        (true, _) => b.vector.into_owned(),
        (_, true) => a.vector.into_owned(),
        _ => {
            fn chosen<T: Clone>(take: &Bits, a: &[T], b: &[T]) -> Vec<T> {
                (0..a.len())
                    .map(|row| if take.get(row) { a[row].clone() } else { b[row].clone() })
                    .collect()
            }
            match (a.vector.decoded(), b.vector.decoded()) {
                (Vector::Int(a), Vector::Int(b)) => Vector::Int(chosen(take, &a, &b).into()),
                (Vector::Float(a), Vector::Float(b)) => Vector::Float(chosen(take, &a, &b).into()),
                (Vector::Scalar(a), Vector::Scalar(b)) => Vector::Scalar(chosen(take, &a, &b).into()),
                (Vector::Decimal(a, scale), Vector::Decimal(b, other)) if scale == other => {
                    Vector::Decimal(chosen(take, &a, &b).into(), scale)
                }
                (Vector::Bool(a), Vector::Bool(b)) => Vector::Bool(Bits::select(take, &a, &b)),
                (Vector::Text(a), Vector::Text(b)) => Vector::Text(
                    chosen(take, &a, &b)
                        .into_iter()
                        .map(|text| Cow::Owned(text.into_owned()))
                        .collect(),
                ),
                _ => return None,
            }
        }
    };
    Some(Evaluated { vector, nulls, unsure })
}

/// What `function` gives for `values`, the values of `arguments`. A row whose
/// argument is nil fails in Lua, or is left to it, so it is unsure.
fn called(
    function: Function,
    values: Vec<Evaluated<'_>>,
    arguments: &[Expr],
    rows: usize,
) -> Option<Evaluated<'static>> {
    let mut unsure = None;
    for value in &values {
        unsure = either(unsure.as_ref(), value.unsure.as_ref());
        unsure = either(unsure.as_ref(), value.nulls.as_ref());
    }
    let first = decoded(&values[0].vector);
    let vector = match (function, &first) {
        (Function::Size | Function::Len, Vector::Text(texts)) => {
            Vector::Int(texts.iter().map(|text| text.len() as i64).collect())
        }
        (Function::Lower | Function::Upper, Vector::Text(texts)) => Vector::Text(
            texts
                .iter()
                .map(|text| {
                    Cow::Owned(match function {
                        Function::Lower => text.to_ascii_lowercase(),
                        _ => text.to_ascii_uppercase(),
                    })
                })
                .collect(),
        ),
        (Function::Sub, Vector::Text(texts)) => {
            let bound = |at: usize| match arguments.get(at) {
                Some(Expr::Int(value)) => Some(*value),
                _ => None,
            };
            let (from, to) = (bound(1)?, bound(2).unwrap_or(-1));
            let mut parts = Vec::with_capacity(rows);
            for (row, text) in texts.iter().enumerate() {
                match substring(text, from, to) {
                    Some(part) => parts.push(Cow::Owned(part.to_string())),
                    None => {
                        unsure.get_or_insert_with(|| Bits::zeros(rows)).set(row);
                        parts.push(Cow::Borrowed(""));
                    }
                }
            }
            Vector::Text(parts)
        }
        (Function::Abs, Vector::Int(values)) => Vector::Int(values.iter().map(|value| value.wrapping_abs()).collect()),
        (Function::Abs, Vector::Float(values)) => Vector::Float(values.iter().map(|value| value.abs()).collect()),
        (Function::Floor | Function::Ceil, Vector::Int(values)) => Vector::Int(Cow::Owned(values.to_vec())),
        (Function::Floor | Function::Ceil, Vector::Float(values)) => {
            let mut wholes = Vec::with_capacity(rows);
            for (row, value) in values.iter().enumerate() {
                let rounded = if function == Function::Floor {
                    value.floor()
                } else {
                    value.ceil()
                };
                match integral(rounded) {
                    Some(whole) => wholes.push(whole),
                    // A float too large for an integer stays a float.
                    None => {
                        unsure.get_or_insert_with(|| Bits::zeros(rows)).set(row);
                        wholes.push(0);
                    }
                }
            }
            Vector::Int(wholes.into())
        }
        (Function::Sqrt, Vector::Int(values)) => {
            Vector::Float(values.iter().map(|value| (*value as f64).sqrt()).collect())
        }
        (Function::Sqrt, Vector::Float(values)) => Vector::Float(values.iter().map(|value| value.sqrt()).collect()),
        (Function::Max | Function::Min, _) => {
            let mut best = first.into_owned();
            for value in &values[1..] {
                let other = decoded(&value.vector);
                // Lua keeps the first of equal values: `math.max` takes a later one only
                // if the best so far is less than it.
                let later = |best: &dyn Fn(usize) -> Option<Ordering>, rows: usize| {
                    Bits::of(rows, |row| match function {
                        Function::Max => best(row) == Some(Ordering::Less),
                        _ => best(row) == Some(Ordering::Greater),
                    })
                };
                best = match (&best, &other) {
                    (Vector::Int(a), Vector::Int(b)) => {
                        let take = later(&|row| Some(a[row].cmp(&b[row])), rows);
                        Vector::Int(
                            (0..rows)
                                .map(|row| if take.get(row) { b[row] } else { a[row] })
                                .collect(),
                        )
                    }
                    (Vector::Float(a), Vector::Float(b)) => {
                        let take = later(&|row| a[row].partial_cmp(&b[row]), rows);
                        Vector::Float(
                            (0..rows)
                                .map(|row| if take.get(row) { b[row] } else { a[row] })
                                .collect(),
                        )
                    }
                    (Vector::Text(a), Vector::Text(b)) => {
                        let take = later(&|row| Some(a[row].as_bytes().cmp(b[row].as_bytes())), rows);
                        Vector::Text(
                            (0..rows)
                                .map(|row| {
                                    Cow::Owned(if take.get(row) {
                                        b[row].to_string()
                                    } else {
                                        a[row].to_string()
                                    })
                                })
                                .collect(),
                        )
                    }
                    _ => return None,
                };
            }
            best
        }
        _ => return None,
    };
    Some(Evaluated {
        vector: vector.into_owned(),
        nulls: None,
        unsure,
    })
}

/// `string.sub(text, from, to)` as Lua works it out on bytes, or `None` where that
/// would split a character.
fn substring(text: &str, from: i64, to: i64) -> Option<&str> {
    let length = text.len() as i64;
    let start = match from {
        from if from > 0 => from,
        0 => 1,
        from if from < -length => 1,
        from => length + from + 1,
    };
    let end = match to {
        to if to > length => length,
        to if to >= 0 => to,
        to if to < -length => 0,
        to => length + to + 1,
    };
    if start > end {
        return Some("");
    }
    text.get(start as usize - 1..end as usize)
}

/// `float` as an integer, if Lua makes it one: it has no fraction and is in range.
fn integral(float: f64) -> Option<i64> {
    ((-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&float) && float.fract() == 0.0)
        .then_some(float as i64)
}

/// A float written in the program as the small decimal it prints as, which is what it
/// becomes when it meets a decimal; see `scalar::arithmetic()`.
fn printed(float: f64) -> Option<(i64, u8)> {
    match Decimal::from(scalar::decimal_of(float).ok()?) {
        Decimal::Small(small) => Some(small.parts()),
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
        Expr::Int(_) | Expr::Float(_) | Expr::Text(_) | Expr::Bool(_) | Expr::Nil | Expr::Scalar(_) => true,
        Expr::Made(_, makers) => makers.iter().all(|name| layout.position(name).is_none()),
        Expr::Not(inner) | Expr::Negate(inner) => gather(inner, batch, layout, leaves)?,
        Expr::Binary(_, left, right) => gather(left, batch, layout, leaves)? && gather(right, batch, layout, leaves)?,
        // A column with the name of the library hides it from a lambda without
        // parameters.
        Expr::Call(function, arguments) => {
            if function
                .library()
                .is_some_and(|(library, _)| layout.position(library).is_some())
            {
                return Ok(false);
            }
            for argument in arguments {
                if !gather(argument, batch, layout, leaves)? {
                    return Ok(false);
                }
            }
            true
        }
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
    let part = |mask: &Option<Bits>, range: Span<usize>| mask.as_ref().map(|mask| mask.part(range));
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
        Expr::Bool(value) => Evaluated::sure(Vector::Bool(match value {
            true => Bits::ones(rows),
            false => Bits::zeros(rows),
        })),
        Expr::Nil => Evaluated {
            vector: Vector::Int(vec![0; rows].into()),
            nulls: Some(Bits::ones(rows)),
            unsure: None,
        },
        Expr::Made(inner, _) => chunk(inner, leaves, range)?,
        Expr::Scalar(Scalar::Decimal(Decimal::Small(small))) => {
            let (mantissa, scale) = small.parts();
            Evaluated::sure(Vector::Decimal(vec![mantissa; rows].into(), scale))
        }
        Expr::Scalar(scalar) if scalar.kind().self_ordered() => {
            Evaluated::sure(Vector::Scalar(vec![scalar.clone(); rows].into()))
        }
        Expr::Scalar(_) => return None,
        Expr::Not(inner) => {
            let inner = chunk(inner, leaves, range)?;
            Evaluated {
                vector: Vector::Bool(truthy(&inner, rows).not()),
                nulls: None,
                unsure: inner.unsure,
            }
        }
        Expr::Call(function, arguments) => {
            let values = arguments
                .iter()
                .map(|argument| chunk(argument, leaves, range.clone()))
                .collect::<Option<Vec<_>>>()?;
            called(*function, values, arguments, rows)?
        }
        // `test and then or otherwise` is `then` where `test` and `then` are true, and
        // `otherwise` elsewhere.
        Expr::Binary(Op::Or, left, otherwise) if let Expr::Binary(Op::And, test, then) = &**left => {
            let test = chunk(test, leaves, range.clone())?;
            let then = chunk(then, leaves, range.clone())?;
            let otherwise = chunk(otherwise, leaves, range)?;
            let take = truthy(&test, rows).and(&truthy(&then, rows));
            let mut chosen = picked(&take, then, otherwise, rows)?;
            chosen.unsure = either(chosen.unsure.as_ref(), test.unsure.as_ref());
            chosen
        }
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
                unsure: either(unsure.as_ref(), nulls.as_ref()),
            }
        }
        Expr::Binary(op, left, right) => {
            let (a, b) = (chunk(left, leaves, range.clone())?, chunk(right, leaves, range)?);
            let unsure = either(a.unsure.as_ref(), b.unsure.as_ref());
            let (a_nulls, b_nulls) = (a.nulls, b.nulls);
            let (mut a, mut b) = (a.vector, b.vector);
            // The rows of a side that are nil, as `Bits` of every row.
            let nil = |nulls: &Option<Bits>| nulls.clone().unwrap_or_else(|| Bits::zeros(rows));
            let result = match op {
                Op::And | Op::Or => match (&a, &b) {
                    (Vector::Bool(a), Vector::Bool(b)) if a_nulls.is_none() && b_nulls.is_none() => {
                        Evaluated::sure(Vector::Bool(if *op == Op::And { a.and(b) } else { a.or(b) }))
                    }
                    // `a and b` is `a` if it is false or nil, and else `b`. `a or b` is
                    // `a` if it is true, and else `b`.
                    (Vector::Bool(a), Vector::Bool(b)) => {
                        let (a_nil, b_nil) = (nil(&a_nulls), nil(&b_nulls));
                        let keeps_a = match op {
                            Op::And => a_nil.or(&a.not()),
                            _ => a.and_not(&a_nil),
                        };
                        Evaluated {
                            vector: Vector::Bool(Bits::select(&keeps_a, a, b)),
                            nulls: Some(Bits::select(&keeps_a, &a_nil, &b_nil)),
                            unsure: None,
                        }
                    }
                    _ => {
                        let a = Evaluated {
                            vector: a,
                            nulls: a_nulls,
                            unsure: None,
                        };
                        let b = Evaluated {
                            vector: b,
                            nulls: b_nulls,
                            unsure: None,
                        };
                        let keeps_a = match op {
                            Op::And => truthy(&a, rows).not(),
                            _ => truthy(&a, rows),
                        };
                        picked(&keeps_a, a, b, rows)?
                    }
                },
                Op::Concat => {
                    let (a, b) = (decoded(&a), decoded(&b));
                    let joined = |row: usize| -> Option<String> {
                        let text = |side: &Vector<'_>| match side {
                            Vector::Text(values) => Some(values[row].to_string()),
                            Vector::Int(values) => Some(values[row].to_string()),
                            _ => None,
                        };
                        Some(text(&a)? + &text(&b)?)
                    };
                    let texts = (0..rows)
                        .map(|row| joined(row).map(Cow::Owned))
                        .collect::<Option<Vec<_>>>()?;
                    // A nil fails in Lua.
                    Evaluated {
                        vector: Vector::Text(texts),
                        nulls: None,
                        unsure: either(a_nulls.as_ref(), b_nulls.as_ref()),
                    }
                }
                Op::Add | Op::Sub | Op::Mul | Op::Div | Op::IntDiv | Op::Mod | Op::Pow => {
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
                    let failing = either(a_nulls.as_ref(), b_nulls.as_ref());
                    Evaluated {
                        vector: result.vector,
                        nulls: None,
                        unsure: either(result.unsure.as_ref(), failing.as_ref()),
                    }
                }
                _ => {
                    let mut compared = compare(*op, &a, &b)?;
                    // A row with a nil side is equal only when both are nil, and is
                    // otherwise unordered.
                    if a_nulls.is_some() || b_nulls.is_some() {
                        let Vector::Bool(values) = &mut compared else {
                            unreachable!("a comparison gives truths");
                        };
                        let (a_nil, b_nil) = (nil(&a_nulls), nil(&b_nulls));
                        let both = a_nil.and(&b_nil);
                        let nil_rows = match op {
                            Op::Eq => both,
                            Op::Ne => both.not(),
                            _ => Bits::zeros(rows),
                        };
                        *values = Bits::select(&a_nil.or(&b_nil), &nil_rows, values);
                    }
                    Evaluated::sure(compared)
                }
            };
            Evaluated {
                unsure: either(unsure.as_ref(), result.unsure.as_ref()),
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
    let longer = |mask: &mut Option<Bits>, more: Option<Bits>, done: usize, length: usize| {
        if more.is_some() || mask.is_some() {
            let all = mask.get_or_insert_with(|| Bits::zeros(done));
            all.extend(&more.unwrap_or_else(|| Bits::zeros(length)));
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

/// The rows of a batch that a test passes, and those whose test Lua must work out.
pub struct Truths {
    pub passed: Bits,
    pub unsure: Option<Bits>,
}

/// The rows of `batch` for which `expr` is true as Lua has it, where only `false` and
/// nil are not, as `Bits`. An unsure row is not passed. `None` gives up.
pub fn truths(expr: &Expr, batch: &dyn Batch, layout: &Layout) -> Result<Option<Truths>> {
    let mut leaves = Vec::new();
    if !gather(expr, batch, layout, &mut leaves)? {
        return Ok(None);
    }
    let parts = chunks(batch.rows(), |range| {
        let rows = range.len();
        let Evaluated { vector, nulls, unsure } = chunk(expr, &leaves, range)?;
        let truths = match vector {
            Vector::Bool(values) => values,
            _ => Bits::ones(rows),
        };
        // A nil is false as Lua has it.
        let truths = match nulls {
            None => truths,
            Some(nulls) => truths.and_not(&nulls),
        };
        Some(match unsure {
            None => (truths, Bits::zeros(rows)),
            Some(unsure) => (truths.and_not(&unsure), unsure),
        })
    });
    let Some(parts) = parts else {
        return Ok(None);
    };
    let (mut passed, mut unsure) = (Bits::zeros(0), Bits::zeros(0));
    for (more, less) in parts {
        passed.extend(&more);
        unsure.extend(&less);
    }
    let unsure = unsure.any().then_some(unsure);
    Ok(Some(Truths { passed, unsure }))
}

/// The rows of `batch` for which `expr` is true as Lua has it, as places. `None` gives
/// up.
pub fn choose(expr: &Expr, batch: &dyn Batch, layout: &Layout) -> Result<Option<Choice>> {
    Ok(truths(expr, batch, layout)?.map(|truths| Choice {
        chosen: truths.passed.places(0),
        unsure: truths.unsure.map_or_else(Vec::new, |unsure| unsure.places(0)),
    }))
}

/// The value of `expr` for `row`, or `None` to leave the row to Lua. It gives what
/// `evaluate()` gives for a batch of that one row, without making one.
pub fn value(expr: &Expr, row: Row<'_>) -> Option<Value<'static>> {
    single(expr, row).map(One::value)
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
    Scalar(Scalar),
}

/// `scalar` if it is of a kind this module works with.
fn one(scalar: Scalar) -> Option<One<'static>> {
    match scalar {
        Scalar::Decimal(Decimal::Small(small)) => {
            let (mantissa, scale) = small.parts();
            Some(One::Decimal(mantissa, scale))
        }
        scalar => scalar.kind().self_ordered().then_some(One::Scalar(scalar)),
    }
}

/// Whether `row` has a column called `name`, which hides a global of that name from a
/// lambda without a parameter.
fn hidden(name: &str, row: Row<'_>) -> bool {
    match row.layout.names_in_records() {
        true => row.record.field(name).is_some(),
        false => row.layout.position(name).is_some(),
    }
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
                Value::Scalar(scalar) => one(scalar)?,
                Value::Str(text) => One::Text(text),
                _ => return None,
            }
        }
        Expr::Int(value) => One::Int(*value),
        Expr::Float(value) => One::Float(*value),
        Expr::Text(text) => One::Text(Cow::Owned(text.clone())),
        Expr::Bool(value) => One::Bool(*value),
        Expr::Nil => One::Nil,
        Expr::Scalar(scalar) => one(scalar.clone())?,
        Expr::Made(inner, makers) => match makers.iter().any(|name| hidden(name, row)) {
            true => return None,
            false => single(inner, row)?,
        },
        Expr::Not(inner) => One::Bool(!single(inner, row)?.truthy()),
        Expr::Call(function, arguments) => {
            if let Some((library, _)) = function.library() {
                if hidden(library, row) {
                    return None;
                }
            }
            let values = arguments
                .iter()
                .map(|argument| single(argument, row))
                .collect::<Option<Vec<_>>>()?;
            single_call(*function, values, arguments)?
        }
        Expr::Negate(inner) => match single(inner, row)? {
            One::Int(value) => One::Int(value.wrapping_neg()),
            One::Float(value) => One::Float(-value),
            One::Decimal(mantissa, scale) => One::Decimal(-mantissa, scale),
            _ => return None,
        },
        // `a and b` is `a` if it is false or nil, and else `b`. `a or b` is `a` if it is
        // true, and else `b`.
        Expr::Binary(op @ (Op::And | Op::Or), left, right) => {
            let a = single(left, row)?;
            match a.truthy() == (*op == Op::And) {
                true => single(right, row)?,
                false => a,
            }
        }
        Expr::Binary(Op::Concat, left, right) => {
            let text = |value: One<'_>| match value {
                One::Text(text) => Some(text.into_owned()),
                One::Int(value) => Some(value.to_string()),
                _ => None,
            };
            One::Text(Cow::Owned(text(single(left, row)?)? + &text(single(right, row)?)?))
        }
        Expr::Binary(op @ (Op::Add | Op::Sub | Op::Mul | Op::Div | Op::IntDiv | Op::Mod | Op::Pow), left, right) => {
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

impl One<'_> {
    fn value(self) -> Value<'static> {
        match self {
            One::Nil => Value::Null,
            One::Int(value) => Value::Int(value),
            One::Float(value) => Value::Float(value),
            One::Decimal(mantissa, scale) => {
                Value::Scalar(Scalar::Decimal(Decimal::fit(mantissa.into(), scale.into())))
            }
            One::Text(text) => Value::Str(Cow::Owned(text.into_owned())),
            One::Bool(value) => Value::Bool(value),
            One::Scalar(scalar) => Value::Scalar(scalar),
        }
    }

    /// Whether Lua takes the value as true: all but nil and `false` are.
    fn truthy(&self) -> bool {
        !matches!(self, One::Nil | One::Bool(false))
    }
}

/// What `function` gives for `values`, as `called()` works it out, or `None` to leave
/// the row to Lua.
fn single_call<'r>(function: Function, values: Vec<One<'r>>, arguments: &[Expr]) -> Option<One<'r>> {
    let mut values = values.into_iter();
    let first = values.next()?;
    Some(match (function, first) {
        (Function::Size | Function::Len, One::Text(text)) => One::Int(text.len() as i64),
        (Function::Lower, One::Text(text)) => One::Text(Cow::Owned(text.to_ascii_lowercase())),
        (Function::Upper, One::Text(text)) => One::Text(Cow::Owned(text.to_ascii_uppercase())),
        (Function::Sub, One::Text(text)) => {
            let bound = |at: usize| match arguments.get(at) {
                Some(Expr::Int(value)) => Some(*value),
                _ => None,
            };
            One::Text(Cow::Owned(
                substring(&text, bound(1)?, bound(2).unwrap_or(-1))?.to_string(),
            ))
        }
        (Function::Abs, One::Int(value)) => One::Int(value.wrapping_abs()),
        (Function::Abs, One::Float(value)) => One::Float(value.abs()),
        (Function::Floor | Function::Ceil, One::Int(value)) => One::Int(value),
        (Function::Floor, One::Float(value)) => One::Int(integral(value.floor())?),
        (Function::Ceil, One::Float(value)) => One::Int(integral(value.ceil())?),
        (Function::Sqrt, One::Int(value)) => One::Float((value as f64).sqrt()),
        (Function::Sqrt, One::Float(value)) => One::Float(value.sqrt()),
        (Function::Max | Function::Min, first @ (One::Int(_) | One::Float(_) | One::Text(_))) => {
            let mut best = first;
            for other in values {
                let order = match (&best, &other) {
                    (One::Int(a), One::Int(b)) => Some(a.cmp(b)),
                    (One::Float(a), One::Float(b)) => a.partial_cmp(b),
                    (One::Text(a), One::Text(b)) => Some(a.as_bytes().cmp(b.as_bytes())),
                    _ => return None,
                };
                let later = match function {
                    Function::Max => order == Some(Ordering::Less),
                    _ => order == Some(Ordering::Greater),
                };
                if later {
                    best = other;
                }
            }
            best
        }
        _ => return None,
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
        (One::Scalar(_), _) | (_, One::Scalar(_)) => {
            match scalar::arithmetic(op.of_scalars()?, &a.value(), &b.value()).ok()? {
                Value::Float(float) => Some(One::Float(float)),
                Value::Scalar(scalar) if scalar.kind().self_ordered() => Some(One::Scalar(scalar)),
                _ => None,
            }
        }
        (One::Int(_), One::Int(0)) if matches!(op, Op::IntDiv | Op::Mod) => None,
        (One::Int(a), One::Int(b)) if matches!(op, Op::IntDiv | Op::Mod) => Some(One::Int(whole(op, *a, *b))),
        (_, _) if matches!(op, Op::IntDiv | Op::Mod | Op::Pow) => {
            Some(One::Float(fractional(op, float(&a)?, float(&b)?)))
        }
        (One::Int(a), One::Int(b)) if op != Op::Div => Some(One::Int(match op {
            Op::Add => a.wrapping_add(*b),
            Op::Sub => a.wrapping_sub(*b),
            _ => a.wrapping_mul(*b),
        })),
        (One::Decimal(a, scale), One::Decimal(b, other)) => decimal(*a, *scale, *b, *other),
        (One::Decimal(a, scale), One::Int(b)) => decimal(*a, *scale, *b, 0),
        (One::Int(a), One::Decimal(b, scale)) => decimal(*a, 0, *b, *scale),
        // Two integers divide to a decimal, which Lua works out.
        (One::Int(_), One::Int(_)) => None,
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
            One::Scalar(scalar) => One::Scalar(scalar.clone()),
        }
    }
    if matches!((a, b), (One::Nil, One::Scalar(_)) | (One::Scalar(_), One::Nil)) {
        return Some(false);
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
        (One::Scalar(a), One::Scalar(b)) => Some(scalar::order(&a, &b)?),
        (One::Bool(a), One::Bool(b)) if matches!(op, Op::Eq | Op::Ne) => return Some((a == b) == (op == Op::Eq)),
        (One::Bool(_), One::Scalar(_)) | (One::Scalar(_), One::Bool(_)) => return None,
        (One::Bool(_), _) | (_, One::Bool(_)) if matches!(op, Op::Eq | Op::Ne) => return Some(op == Op::Ne),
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
        Expr::Scalar(Scalar::Decimal(Decimal::Small(small))) => {
            let (mantissa, scale) = small.parts();
            bounded(Bounds::Decimal(mantissa.into(), mantissa.into(), scale.into()))
        }
        Expr::Made(inner, makers) if makers.iter().all(|name| layout.position(name).is_none()) => {
            self::range(inner, summary, layout)
        }
        Expr::Scalar(_) | Expr::Made(..) | Expr::Bool(_) | Expr::Nil | Expr::Call(..) => None,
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
                Op::IntDiv | Op::Mod | Op::Pow | Op::Concat => None,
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
                Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => {
                    Slice::Decimal64(Cow::Owned(vec![small.mantissa()]), i64::from(small.scale()))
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
    fn pairs_the_columns_a_condition_compares() {
        let paired = |body: &str| paired_columns(body, "o", "c");
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(paired("o.customer_id == c.id"), [pair("customer_id", "id")]);
        assert_eq!(
            paired("c.id == o.cid and o.at >= c.since and o['r'] == c.region"),
            [pair("cid", "id"), pair("r", "region")]
        );
        assert_eq!(paired("o.id == c.id and (o.a > 1 or c.b)"), [pair("id", "id")]);
        assert!(paired("o.id == c.id or o.x == c.x").is_empty());
        assert!(paired("o.a == o.b and c.a == 1").is_empty());
        assert!(paired("o.email:lower() == c.email").is_empty());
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
        assert_eq!(parse("7.0 / 2", None, &[]), Some(Expr::Float(3.5)));
        // Two integers divide to a decimal as the program runs.
        assert_eq!(
            parse("7 / 2", None, &[]),
            Some(Expr::Binary(Op::Div, Box::new(Expr::Int(7)), Box::new(Expr::Int(2))))
        );
        for read in [
            "a // 2",
            "a % 2",
            "a ^ 2",
            "a .. b",
            "#a",
            "a == nil",
            "true",
            "a:upper()",
            "math.abs(a) + 1",
            "string.sub(a, 2, -1)",
            "a > 1 and 'x' or 'y'",
        ] {
            assert!(parse(read, None, &["r"]).is_some(), "{read}");
        }
        assert_eq!(parse("2 ^ 3", None, &[]), Some(Expr::Float(8.0)));
        assert_eq!(parse("-2 ^ 2", None, &[]), Some(Expr::Float(-4.0)));
        assert_eq!(parse("7 // 2", None, &[]), Some(Expr::Int(3)));
        assert_eq!(parse("-7 % 3", None, &[]), Some(Expr::Int(2)));
        assert_eq!(
            parse("a .. b .. c", None, &[]),
            Some(Expr::Binary(
                Op::Concat,
                column("a"),
                Box::new(Expr::Binary(Op::Concat, column("b"), column("c")))
            ))
        );
        for left in [
            "f(a)",
            "math.abs",
            "math.abs(a, 1)",
            "math.log(a)",
            "string.sub(a, b)",
            "a:b()",
            "a ... b",
            "a::b",
            "r.math.abs(a)",
            "a.b",
            "a[1]",
            "a -- b",
            "0x10",
            "1e",
            "5.",
            "a and",
            "(a",
            "'a\\n'",
            "[[a]]",
            "a b",
            "r",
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

    #[test]
    fn a_local_is_the_constant_it_holds() {
        let locals = [
            ("lo".to_string(), Expr::Int(-5)),
            ("zero".to_string(), Expr::Int(0)),
            ("word".to_string(), Expr::Text("ann".to_string())),
            ("math".to_string(), Expr::Int(1)),
            ("uuid".to_string(), Expr::Int(1)),
            ("nought".to_string(), Expr::Int(0)),
        ]
        .map(|(name, value)| Local {
            written: name == "nought",
            name,
            value,
        });
        let makers: Vec<Maker> = Maker::all().collect();
        let names = Names {
            locals: &locals,
            makers: &makers,
            ..Names::default()
        };
        let read = |body: &str, row| parse_with(body, row, names).map(|expr| expr.to_string());
        for (body, row, written) in [
            ("id >= lo", None, "id >= -5"),
            ("id >= lo * 2 + 1", None, "id >= -9"),
            ("id ^ lo", None, "id ^ (-5)"),
            ("r.lo >= lo", Some("r"), "lo >= -5"),
            ("name == word", None, "name == \"ann\""),
            // Only a 0 that Lua has in the code is added.
            ("id - nought", None, "id + 0"),
            ("id - zero", None, "id - 0"),
            ("id - 0", None, "id + 0"),
            (
                "seen > timestamp('2024-03-08T00:00:00Z') - days(7)",
                None,
                "seen > timestamp(\"2024-03-01T00:00:00Z\")",
            ),
            (
                "seen + -hours(1.5) > seen",
                None,
                "seen + duration(\"1h 30m ago\") > seen",
            ),
            (
                "r.date >= date('2024-03-01')",
                Some("r"),
                "date >= date(\"2024-03-01\")",
            ),
            (
                "a < decimal '1.50' or b == int128(-lo)",
                None,
                "a < decimal(\"1.50\") or b == int128(\"5\")",
            ),
        ] {
            assert_eq!(read(body, row).as_deref(), Some(written), "{body}");
        }
        for left in [
            "math.abs(id)",
            "lo.x",
            "lo(id)",
            "word 'x'",
            "date(id)",
            "date('x')",
            "date('')",
            "date('2024-03-01', '%Y')",
            "date('2024-03-01').year",
            "days('7')",
            "days(id)",
            "money('1 EUR')",
            "uuid('0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b')",
        ] {
            assert_eq!(read(left, None), None, "{left}");
        }
        assert_eq!(unread("id > 1 and date(id) == id", None, names), Some("date(id) == id"));
        assert_eq!(parse("date('2024-03-01')", None, &[]), None);
    }

    #[test]
    fn an_expression_is_written_as_it_is_read() {
        for body in [
            "a",
            "-a",
            "-(-a)",
            "not a",
            "a + b * 2",
            "(a + b) * 2",
            "a - (b - 1)",
            "a - b - 1",
            "a .. b .. \"x\"",
            "(a .. b) .. \"x\"",
            "a ^ b ^ 2",
            "(a ^ b) ^ 2",
            "(-a) ^ 2",
            "-a ^ 2",
            "not (a == 1)",
            "a == nil or b ~= 1.5 and c >= -2",
            "(a or b) and c",
            "#name > 3",
            "#(a .. b)",
            "math.abs(a - 1) < 0.5",
            "string.sub(name, 1, 3) == \"ann\"",
            "math.max(a, b, 7) // 2 % 3",
        ] {
            let expr = parse(body, None, &[]).unwrap_or_else(|| panic!("{body} is native"));
            let written = expr.to_string();
            assert_eq!(
                parse(&written, None, &[]),
                Some(expr),
                "{body} was written as {written}"
            );
        }
    }

    /// `value()` gives what `evaluate()` gives for a batch of the same one row, where
    /// the batch does not give up.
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
            "a // b",
            "a % b",
            "a ^ b",
            "a .. 'x'",
            "#a",
            "a and b",
            "a or b",
            "a > 1 and a or b",
            "not a",
            "a == nil",
            "a == true",
            "math.abs(a)",
            "math.floor(a)",
            "math.max(a, b)",
            "a:upper()",
            "a:sub(2)",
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
                    // A batch gives up where its columns are of kinds it does not
                    // join, as for `a or b` of text and a number.
                    let one = OneRow(&record);
                    let Some(batch) = evaluate(&expr, &one, &layout).ok().flatten() else {
                        continue;
                    };
                    let batch = (!batch.is_unsure(0)).then(|| batch.value(0));
                    // As text, so that a float that is not a number equals itself.
                    let (single, batch) = (format!("{:?}", value(&expr, row)), format!("{batch:?}"));
                    assert_eq!(single, batch, "{body} with a = {a:?}, b = {b:?}");
                }
            }
        }
    }
}

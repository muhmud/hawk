//! The expressions of a bound statement: how one is worked out for a row, and which of
//! them hawk's stages can work out a column at a time.
//!
//! Glossary:
//!   sub       a subquery in an expression. Its plan runs once, before the plan that
//!             holds it, and what it found is looked up for each row
//!   key       what a correlated sub is looked up by, e.g. `o.id` in
//!             `exists (select 1 from items i where i.order_id = o.id)`

use std::borrow::Cow;
use std::cmp::Ordering;
use std::rc::Rc;

use anyhow::Result;
use regex::Regex;

use super::function::Builtin;
use super::value::{self, Interval};
use super::{fail, Type, CARDINALITY, MISMATCH};
use crate::group::Keys;
use crate::native;
use crate::record::Record;
use crate::scalar::{Op, Scalar};
use crate::value::Value;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Compare {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Compare {
    fn holds(self, order: Ordering) -> bool {
        match self {
            Compare::Eq => order == Ordering::Equal,
            Compare::Ne => order != Ordering::Equal,
            Compare::Lt => order == Ordering::Less,
            Compare::Le => order != Ordering::Greater,
            Compare::Gt => order == Ordering::Greater,
            Compare::Ge => order != Ordering::Less,
        }
    }

    /// The comparison that holds of `b` and `a` where this one holds of `a` and `b`.
    pub fn flipped(self) -> Compare {
        match self {
            Compare::Lt => Compare::Gt,
            Compare::Le => Compare::Ge,
            Compare::Gt => Compare::Lt,
            Compare::Ge => Compare::Le,
            same => same,
        }
    }

    fn native(self) -> native::Op {
        match self {
            Compare::Eq => native::Op::Eq,
            Compare::Ne => native::Op::Ne,
            Compare::Lt => native::Op::Lt,
            Compare::Le => native::Op::Le,
            Compare::Gt => native::Op::Gt,
            Compare::Ge => native::Op::Ge,
        }
    }
}

/// How `like` and the regular expression operators match.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pattern {
    Like,
    Regex,
}

/// The numbers of a column or an expression that hawk's native arithmetic works on as SQL does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Numbers {
    Floats,
    Decimals,
}

impl Numbers {
    /// Those of the values of a schema's field.
    pub fn of(kind: &crate::schema::Kind) -> Option<Numbers> {
        use crate::schema::Kind;
        match kind {
            Kind::Number => Some(Numbers::Floats),
            Kind::Scalar(crate::scalar::Kind::Decimal) => Some(Numbers::Decimals),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Expr {
    /// The column of the input at this position.
    Column(usize),
    /// A column of the query around, which `bind` takes out of a subquery.
    Outer(usize),
    /// The aggregate or the windowed column of this number, which `bind` replaces with
    /// the column it is worked out in.
    Aggregate(usize),
    Windowed(usize),
    /// A parameter, counted from 0.
    Param(usize),
    Const(Value<'static>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Compare(Compare, Box<Expr>, Box<Expr>),
    /// `a is distinct from b`, which takes two nulls as equal.
    Distinct(Box<Expr>, Box<Expr>),
    IsNull(Box<Expr>),
    Arithmetic(Op, Box<Expr>, Box<Expr>),
    Remainder(Box<Expr>, Box<Expr>),
    Negate(Box<Expr>),
    /// A date or a time, moved by an interval, or back by it.
    Moved(Box<Expr>, Interval, bool),
    Case(Vec<(Expr, Expr)>, Box<Expr>),
    In(Box<Expr>, Vec<Expr>),
    /// Whether the value is one of a list, as `x = any(list)` asks.
    OneOf(Box<Expr>, Box<Expr>),
    /// The text, the pattern, the escape of a `like`, and whether case is ignored.
    Matches(Pattern, Box<Expr>, Box<Expr>, Option<char>, bool),
    /// As `Matches`, with the pattern compiled.
    Compiled(Box<Expr>, Rc<Regex>),
    Cast(Box<Expr>, Type),
    Call(&'static Builtin, Vec<Expr>),
    /// The sub of this number, with its keys and then, for `in`, the value looked for.
    Sub(usize, Vec<Expr>),
    /// `Sub` once the sub has run.
    Found(Rc<Found>, Vec<Expr>),
}

/// What a sub found, by its keys.
#[derive(Debug)]
pub enum Found {
    /// The value of each key, where a key with more than one row has `None`. `empty` is
    /// the value where there is no row.
    Scalar {
        keys: Known,
        values: Vec<Option<Value<'static>>>,
        empty: Value<'static>,
    },
    /// `exists`. With `rest`, a row is found only if it passes `rest`, whose columns are
    /// those of the row and then the expressions that follow the `width` keys.
    Exists {
        keys: Known,
        width: usize,
        rows: Vec<Vec<Vec<Value<'static>>>>,
        rest: Option<Expr>,
    },
    /// `in`: each key with each of its values, the keys that have a null among them, and
    /// the keys that have any.
    In { pairs: Known, nulls: Known, any: Known },
}

/// Keys that a sub found.
#[derive(Default)]
pub struct Known(pub Keys);

impl std::fmt::Debug for Known {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} keys", self.0.len())
    }
}

/// What the parts of a bound expression stand for in one run.
pub struct Context {
    pub params: Vec<Value<'static>>,
    /// What each sub found, once it has run.
    pub found: Vec<std::cell::OnceCell<Rc<Found>>>,
}

pub fn null() -> Expr {
    Expr::Const(Value::Null)
}

impl Expr {
    /// Calls `f` with each part of the expression that is directly in it.
    fn parts(&self, f: &mut dyn FnMut(&Expr)) {
        match self {
            Expr::Column(_)
            | Expr::Outer(_)
            | Expr::Aggregate(_)
            | Expr::Windowed(_)
            | Expr::Param(_)
            | Expr::Const(_) => {}
            Expr::And(parts) | Expr::Or(parts) | Expr::Call(_, parts) | Expr::Sub(_, parts) | Expr::Found(_, parts) => {
                parts.iter().for_each(f)
            }
            Expr::Not(a)
            | Expr::IsNull(a)
            | Expr::Negate(a)
            | Expr::Moved(a, ..)
            | Expr::Compiled(a, _)
            | Expr::Cast(a, _) => f(a),
            Expr::Compare(_, a, b)
            | Expr::OneOf(a, b)
            | Expr::Distinct(a, b)
            | Expr::Arithmetic(_, a, b)
            | Expr::Remainder(a, b)
            | Expr::Matches(_, a, b, ..) => {
                f(a);
                f(b);
            }
            Expr::Case(whens, otherwise) => {
                for (when, then) in whens {
                    f(when);
                    f(then);
                }
                f(otherwise);
            }
            Expr::In(value, list) => {
                f(value);
                list.iter().for_each(f);
            }
        }
    }

    /// The expression with each part directly in it replaced by what `f` gives for it.
    pub fn mapped(&self, f: &mut dyn FnMut(&Expr) -> Result<Expr>) -> Result<Expr> {
        let mut boxed = |part: &Expr| f(part).map(Box::new);
        Ok(match self {
            Expr::Column(_)
            | Expr::Outer(_)
            | Expr::Aggregate(_)
            | Expr::Windowed(_)
            | Expr::Param(_)
            | Expr::Const(_) => self.clone(),
            Expr::Not(a) => Expr::Not(boxed(a)?),
            Expr::IsNull(a) => Expr::IsNull(boxed(a)?),
            Expr::Negate(a) => Expr::Negate(boxed(a)?),
            Expr::Moved(a, by, back) => Expr::Moved(boxed(a)?, *by, *back),
            Expr::Compiled(a, regex) => Expr::Compiled(boxed(a)?, regex.clone()),
            Expr::Cast(a, kind) => Expr::Cast(boxed(a)?, *kind),
            Expr::Compare(op, a, b) => Expr::Compare(*op, boxed(a)?, boxed(b)?),
            Expr::Distinct(a, b) => Expr::Distinct(boxed(a)?, boxed(b)?),
            Expr::OneOf(a, b) => Expr::OneOf(boxed(a)?, boxed(b)?),
            Expr::Arithmetic(op, a, b) => Expr::Arithmetic(*op, boxed(a)?, boxed(b)?),
            Expr::Remainder(a, b) => Expr::Remainder(boxed(a)?, boxed(b)?),
            Expr::Matches(pattern, a, b, escape, loose) => {
                Expr::Matches(*pattern, boxed(a)?, boxed(b)?, *escape, *loose)
            }
            Expr::And(parts) => Expr::And(parts.iter().map(f).collect::<Result<_>>()?),
            Expr::Or(parts) => Expr::Or(parts.iter().map(f).collect::<Result<_>>()?),
            Expr::Call(function, parts) => Expr::Call(function, parts.iter().map(f).collect::<Result<_>>()?),
            Expr::Sub(number, parts) => Expr::Sub(*number, parts.iter().map(f).collect::<Result<_>>()?),
            Expr::Found(found, parts) => Expr::Found(found.clone(), parts.iter().map(f).collect::<Result<_>>()?),
            Expr::In(value, list) => Expr::In(Box::new(f(value)?), list.iter().map(f).collect::<Result<_>>()?),
            Expr::Case(whens, otherwise) => Expr::Case(
                whens
                    .iter()
                    .map(|(when, then)| Ok((f(when)?, f(then)?)))
                    .collect::<Result<_>>()?,
                Box::new(f(otherwise)?),
            ),
        })
    }

    /// Whether `test` is true of any part of the expression, or of itself.
    pub fn any(&self, test: &dyn Fn(&Expr) -> bool) -> bool {
        if test(self) {
            return true;
        }
        let mut found = false;
        self.parts(&mut |part| found |= part.any(test));
        found
    }

    /// Adds the columns the expression reads to `columns`, once each.
    pub fn columns(&self, columns: &mut Vec<usize>) {
        if let Expr::Column(at) = self {
            if !columns.contains(at) {
                columns.push(*at);
            }
        }
        self.parts(&mut |part| part.columns(columns));
    }

    /// Whether the expression reads no row.
    pub fn fixed(&self) -> bool {
        !self.any(&|part| {
            matches!(
                part,
                Expr::Column(_) | Expr::Outer(_) | Expr::Aggregate(_) | Expr::Windowed(_)
            )
        })
    }

    /// The expression with its columns moved as `place` says.
    pub fn moved(&self, place: &dyn Fn(usize) -> usize) -> Expr {
        match self {
            Expr::Column(at) => Expr::Column(place(*at)),
            _ => self
                .mapped(&mut |part| Ok(part.moved(place)))
                .expect("moving columns does not fail"),
        }
    }

    /// The tests that `and` joins in the expression, e.g. `a` and `b or c` of
    /// `a and (b or c)`, and of `(a and b) or (a and c)`.
    pub fn conjuncts(self) -> Vec<Expr> {
        match self {
            Expr::And(parts) => parts.into_iter().flat_map(Expr::conjuncts).collect(),
            Expr::Or(parts) => {
                let mut branches: Vec<Vec<Expr>> = parts.into_iter().map(Expr::conjuncts).collect();
                let text = |test: &Expr| format!("{test:?}");
                let written: Vec<Vec<String>> = branches
                    .iter()
                    .map(|branch| branch.iter().map(text).collect())
                    .collect();
                let mut shared = Vec::new();
                for test in branches.first().cloned().unwrap_or_default() {
                    let wanted = text(&test);
                    if written.iter().all(|branch| branch.contains(&wanted)) {
                        branches
                            .iter_mut()
                            .for_each(|branch| branch.retain(|test| text(test) != wanted));
                        shared.push(test);
                    }
                }
                // A branch with nothing else is true where the shared tests are.
                if !branches.iter().any(Vec::is_empty) {
                    shared.push(Expr::Or(branches.into_iter().filter_map(Expr::joined).collect()));
                }
                shared
            }
            other => vec![other],
        }
    }

    pub fn joined(mut tests: Vec<Expr>) -> Option<Expr> {
        match tests.len() {
            0 => None,
            1 => tests.pop(),
            _ => Some(Expr::And(tests)),
        }
    }

    /// The expression for one run: with parameters and subs replaced by their values,
    /// and the parts that read no row worked out.
    pub fn resolved(&self, context: &Context) -> Result<Expr> {
        let resolved = match self {
            Expr::Param(at) => {
                return Ok(Expr::Const(context.params.as_slice().get(*at).cloned().ok_or_else(
                    || fail("08P01", format!("the statement needs a value for ${}", at + 1)),
                )?))
            }
            Expr::Sub(number, parts) => Expr::Found(
                context.found[*number]
                    .get()
                    .expect("a sub runs before what reads it is resolved")
                    .clone(),
                parts.iter().map(|part| part.resolved(context)).collect::<Result<_>>()?,
            ),
            _ => self.mapped(&mut |part| part.resolved(context))?,
        };
        let resolved = match resolved {
            Expr::Matches(pattern, text, written, escape, loose) => match &*written {
                Expr::Const(Value::Null) => return Ok(null()),
                Expr::Const(value) => {
                    let regex = compiled(pattern, &value::shown(value), escape, loose)?;
                    Expr::Compiled(text, Rc::new(regex))
                }
                _ => Expr::Matches(pattern, text, written, escape, loose),
            },
            other => other,
        };
        // A branch of `case` that is not taken may fail, e.g. `1 / 0`, and so may the
        // rest of an `and`.
        let mut settled = !matches!(
            resolved,
            Expr::Const(_) | Expr::Column(_) | Expr::Outer(_) | Expr::Aggregate(_) | Expr::Windowed(_)
        );
        resolved.parts(&mut |part| settled &= matches!(part, Expr::Const(_)));
        match settled {
            true => Ok(Expr::Const(resolved.value(&Vec::<Value<'_>>::new())?.owned())),
            false => Ok(resolved),
        }
    }

    /// The truth of the expression for `row`, or `None` if it is null.
    pub fn truth(&self, row: &dyn Record) -> Result<Option<bool>> {
        match &self.value(row)? {
            Value::Bool(bool) => Ok(Some(*bool)),
            Value::Null => Ok(None),
            other => Err(fail(MISMATCH, format!("{} is not a boolean", other.text()))),
        }
    }

    /// What the expression, which is resolved, gives for `row`.
    pub fn value<'r>(&'r self, row: &'r dyn Record) -> Result<Value<'r>> {
        let truth = |truth: Option<bool>| truth.map_or(Value::Null, Value::Bool);
        Ok(match self {
            Expr::Column(at) => row.get(*at),
            Expr::Const(value) => value.borrowed(),
            Expr::And(parts) => {
                let mut result = Some(true);
                for part in parts {
                    match part.truth(row)? {
                        Some(true) => {}
                        Some(false) => return Ok(truth(Some(false))),
                        None => result = None,
                    }
                }
                truth(result)
            }
            Expr::Or(parts) => {
                let mut result = Some(false);
                for part in parts {
                    match part.truth(row)? {
                        Some(false) => {}
                        Some(true) => return Ok(truth(Some(true))),
                        None => result = None,
                    }
                }
                truth(result)
            }
            Expr::Not(part) => truth(part.truth(row)?.map(|holds| !holds)),
            Expr::Compare(op, a, b) => truth(compared(*op, &a.value(row)?, &b.value(row)?)?),
            Expr::Distinct(a, b) => {
                let (a, b) = (a.value(row)?, b.value(row)?);
                truth(Some(match (&a, &b) {
                    (Value::Null, Value::Null) => false,
                    (Value::Null, _) | (_, Value::Null) => true,
                    (a, b) => compared(Compare::Ne, a, b)? == Some(true),
                }))
            }
            Expr::IsNull(a) => truth(Some(matches!(a.value(row)?, Value::Null))),
            Expr::Arithmetic(op, a, b) => value::arithmetic(*op, &a.value(row)?, &b.value(row)?)?,
            Expr::Remainder(a, b) => value::remainder(&a.value(row)?, &b.value(row)?)?,
            Expr::Negate(a) => {
                let a = a.value(row)?;
                match &a {
                    Value::Null => Value::Null,
                    Value::Float(float) => Value::Float(-float),
                    Value::Scalar(Scalar::Duration(length)) => value::duration(-*length),
                    a => value::arithmetic(Op::Sub, &Value::Int(0), a)?,
                }
            }
            Expr::Moved(a, by, back) => value::moved(&a.value(row)?, by, *back)?,
            Expr::Case(whens, otherwise) => {
                for (when, then) in whens {
                    if when.truth(row)? == Some(true) {
                        return then.value(row);
                    }
                }
                otherwise.value(row)?
            }
            Expr::In(value, list) => {
                let value = value.value(row)?;
                let mut result = Some(false);
                for item in list {
                    match compared(Compare::Eq, &value, &item.value(row)?)? {
                        Some(true) => return Ok(truth(Some(true))),
                        Some(false) => {}
                        None => result = None,
                    }
                }
                truth(result)
            }
            Expr::OneOf(a, list) => {
                let (a, list) = (a.value(row)?, list.value(row)?);
                let items: &[Value<'_>] = match &list {
                    Value::Null => return Ok(truth(None)),
                    Value::Array(items) => items,
                    other => return Err(fail(MISMATCH, format!("{} is not a list", other.text()))),
                };
                let mut result = Some(false);
                for item in items {
                    match compared(Compare::Eq, &a, item)? {
                        Some(true) => return Ok(truth(Some(true))),
                        Some(false) => {}
                        None => result = None,
                    }
                }
                truth(result)
            }
            Expr::Compiled(a, regex) => match &a.value(row)? {
                Value::Null => truth(None),
                Value::Str(text) => truth(Some(regex.is_match(text))),
                other => truth(Some(regex.is_match(&value::shown(other)))),
            },
            Expr::Matches(pattern, a, b, escape, loose) => match (&a.value(row)?, &b.value(row)?) {
                (Value::Null, _) | (_, Value::Null) => truth(None),
                (a, b) => {
                    let regex = compiled(*pattern, &value::shown(b), *escape, *loose)?;
                    truth(Some(regex.is_match(&value::shown(a))))
                }
            },
            Expr::Cast(a, kind) => value::cast(&a.value(row)?, *kind)?,
            Expr::Call(function, arguments) => {
                let values = arguments
                    .iter()
                    .map(|argument| argument.value(row))
                    .collect::<Result<Vec<_>>>()?;
                if function.strict && values.iter().any(|value| matches!(value, Value::Null)) {
                    return Ok(Value::Null);
                }
                (function.run)(&values)?
            }
            Expr::Found(found, parts) => {
                let values = parts.iter().map(|part| part.value(row)).collect::<Result<Vec<_>>>()?;
                found.look(&values)?
            }
            Expr::Outer(_) | Expr::Aggregate(_) | Expr::Windowed(_) | Expr::Param(_) | Expr::Sub(..) => {
                unreachable!("bind() and resolved() replace these")
            }
        })
    }

    /// The expression as hawk's stages work one out, if they do. `names` gives the name
    /// of each column.
    ///
    /// NOTE: where the result is not null it is what `value()` gives. A null may give up
    /// and leave the row to `value()`, or give false for a test, which `where` takes as it
    /// takes null.
    pub fn native(&self, names: &dyn Fn(usize) -> String) -> Option<native::Expr> {
        let both = |op: native::Op, a: &Expr, b: &Expr| {
            let (a, b) = (a.native(names)?, b.native(names)?);
            Some(native::Expr::Binary(op, Box::new(a), Box::new(b)))
        };
        let joined = |op: native::Op, parts: &[Expr]| {
            let mut parts = parts.iter().map(|part| part.native_test(names));
            let first = parts.next()??;
            parts.try_fold(first, |all, part| {
                Some(native::Expr::Binary(op, Box::new(all), Box::new(part?)))
            })
        };
        match self {
            Expr::Column(at) => Some(native::Expr::Column(names(*at))),
            Expr::Const(value) => Some(match value {
                Value::Int(int) => native::Expr::Int(*int),
                Value::Float(float) if !float.is_nan() => native::Expr::Float(*float),
                Value::Str(text) => native::Expr::Text(text.to_string()),
                Value::Scalar(scalar) => native::Expr::Scalar(scalar.clone()),
                _ => return None,
            }),
            Expr::And(parts) => joined(native::Op::And, parts),
            Expr::Or(parts) => joined(native::Op::Or, parts),
            Expr::Compare(op, a, b) => {
                let compared = both(op.native(), a, b)?;
                // `nil ~= 5` and `nil == nil` are true in hawk and null in SQL.
                let sides = [a, b].into_iter().filter(|side| !matches!(***side, Expr::Const(_)));
                let nulls: Vec<native::Expr> = match op {
                    Compare::Ne => sides.map(|side| side.native(names)).collect::<Option<_>>()?,
                    Compare::Eq if sides.clone().count() == 2 => vec![a.native(names)?],
                    _ => Vec::new(),
                };
                Some(nulls.into_iter().fold(compared, |test, side| {
                    let held = native::Expr::Binary(native::Op::Ne, Box::new(side), Box::new(native::Expr::Nil));
                    native::Expr::Binary(native::Op::And, Box::new(held), Box::new(test))
                }))
            }
            _ => None,
        }
    }

    /// `native()` for a test, which is one only if it gives true or false.
    pub fn native_test(&self, names: &dyn Fn(usize) -> String) -> Option<native::Expr> {
        match self {
            Expr::And(_) | Expr::Or(_) | Expr::Compare(..) => self.native(names),
            Expr::IsNull(inner) => match &**inner {
                Expr::Column(at) => Some(native::Expr::Binary(
                    native::Op::Eq,
                    Box::new(native::Expr::Column(names(*at))),
                    Box::new(native::Expr::Nil),
                )),
                _ => None,
            },
            Expr::Not(inner) => match &**inner {
                Expr::IsNull(column) => match &**column {
                    Expr::Column(at) => Some(native::Expr::Binary(
                        native::Op::Ne,
                        Box::new(native::Expr::Column(names(*at))),
                        Box::new(native::Expr::Nil),
                    )),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }

    /// `native()` for a value that is not a test, with the numbers it gives. Arithmetic on
    /// floats and on decimals is native, as whole numbers fail in SQL where they overflow and
    /// hawk's wrap. `numbers` says which a column has, if it has either.
    pub fn native_value(
        &self,
        names: &dyn Fn(usize) -> String,
        numbers: &dyn Fn(usize) -> Option<Numbers>,
    ) -> Option<(native::Expr, Numbers)> {
        match self {
            Expr::Column(at) => Some((self.native(names)?, numbers(*at)?)),
            Expr::Const(Value::Float(_)) => Some((self.native(names)?, Numbers::Floats)),
            Expr::Const(Value::Scalar(Scalar::Decimal(_))) => Some((self.native(names)?, Numbers::Decimals)),
            Expr::Arithmetic(op, a, b) if *op != Op::Div => {
                let op = match op {
                    Op::Add => native::Op::Add,
                    Op::Sub => native::Op::Sub,
                    _ => native::Op::Mul,
                };
                let whole = |side: &Expr| match side {
                    Expr::Const(Value::Int(int)) => Some(native::Expr::Int(*int)),
                    _ => None,
                };
                let (a, b, kind) = match (whole(a), whole(b)) {
                    (Some(a), None) => {
                        let (b, kind) = b.native_value(names, numbers)?;
                        (a, b, kind)
                    }
                    (None, Some(b)) => {
                        let (a, kind) = a.native_value(names, numbers)?;
                        (a, b, kind)
                    }
                    _ => {
                        let ((a, kind), (b, other)) =
                            (a.native_value(names, numbers)?, b.native_value(names, numbers)?);
                        (a, b, (kind == other).then_some(kind)?)
                    }
                };
                Some((native::Expr::Binary(op, Box::new(a), Box::new(b)), kind))
            }
            _ => None,
        }
    }
}

/// Whether `op` holds of two values, or `None` if one is null.
pub fn compared(op: Compare, a: &Value<'_>, b: &Value<'_>) -> Result<Option<bool>> {
    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        return Ok(None);
    }
    Ok(Some(match value::order(a, b)? {
        Some(order) => op.holds(order),
        None => op == Compare::Ne,
    }))
}

/// The regular expression of a pattern.
fn compiled(pattern: Pattern, text: &str, escape: Option<char>, loose: bool) -> Result<Regex> {
    let written = match pattern {
        Pattern::Regex => Cow::Borrowed(text),
        Pattern::Like => {
            let mut written = String::from("(?s)^");
            let mut letters = text.chars();
            while let Some(letter) = letters.next() {
                match letter {
                    '%' => written.push_str(".*"),
                    '_' => written.push('.'),
                    letter => {
                        let letter = match Some(letter) == escape {
                            true => letters
                                .next()
                                .ok_or_else(|| fail("22025", "LIKE pattern must not end with escape character"))?,
                            false => letter,
                        };
                        written.push_str(&regex::escape(letter.encode_utf8(&mut [0; 4])));
                    }
                }
            }
            written.push('$');
            Cow::Owned(written)
        }
    };
    regex::RegexBuilder::new(&written)
        .case_insensitive(loose)
        .build()
        .map_err(|_| fail("2201B", format!("invalid regular expression: {text}")))
}

impl Found {
    /// What the sub gives for `values`, its keys and then what `Expr::Sub` has after them.
    fn look(&self, values: &[Value<'_>]) -> Result<Value<'static>> {
        let null = |values: &[Value<'_>]| values.iter().any(|value| matches!(value, Value::Null));
        Ok(match self {
            Found::Scalar {
                keys,
                values: found,
                empty,
            } => match keys.0.find(values) {
                Some(at) if !null(values) => found[at].clone().ok_or_else(|| {
                    fail(
                        CARDINALITY,
                        "more than one row returned by a subquery used as an expression",
                    )
                })?,
                _ => empty.clone(),
            },
            Found::Exists {
                keys,
                width,
                rows,
                rest,
            } => {
                let (key, more) = values.split_at(*width);
                let found = keys.0.find(key).filter(|_| !null(key));
                Value::Bool(match (found, rest) {
                    (None, _) => false,
                    (Some(_), None) => true,
                    (Some(at), Some(rest)) => {
                        let mut holds = false;
                        for row in &rows[at] {
                            let row: Vec<Value<'_>> = row
                                .iter()
                                .map(Value::borrowed)
                                .chain(more.iter().map(Value::borrowed))
                                .collect();
                            if rest.truth(&row)? == Some(true) {
                                holds = true;
                                break;
                            }
                        }
                        holds
                    }
                })
            }
            Found::In { pairs, nulls, any } => {
                let (value, key) = values.split_last().expect("`in` has the value it looks for");
                if null(key) || any.0.find(key).is_none() {
                    return Ok(Value::Bool(false));
                }
                match value {
                    Value::Null => Value::Null,
                    _ if pairs.0.find(values).is_some() => Value::Bool(true),
                    _ if nulls.0.find(key).is_some() => Value::Null,
                    _ => Value::Bool(false),
                }
            }
        })
    }
}

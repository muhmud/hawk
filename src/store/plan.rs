//! How a read of a table finds its rows: every page in key order, the pages of a range
//! of keys, or the entries of an index between two bounds, chosen from the tests that
//! the read's stream starts with.
//!
//! Glossary:
//!   test       a native test that every row the read gives must pass, as
//!              `Stage::tests()` gives them, e.g. `customer == "ann" and qty > 5`
//!   condition  a comparison of a field with a constant within the tests, joined to the
//!              rest by `and`, e.g. `qty > 5`
//!   bounds     the least and the greatest key of the entries of an index, or of the
//!              rows, that a read takes
//!   range      the rows whose keys are within bounds, which conditions on the table's
//!              key fields give: equal values for its first fields, then a range for
//!              the next, e.g. `region == "eu" and id >= 100` for the key `region, id`.
//!              It is read a page at a time, from the page that holds the lower bound
//!   share      the pages within bounds, over all the pages of the index or the rows,
//!              which stands for the share of the rows the read takes. Both are those of
//!              one partition if the read takes one alone
//!
//! NOTE: an index or a range only finds the rows to read. The tests still run on each,
//! so bounds may take in rows that fail them, but must not leave out a row that passes.

use anyhow::{bail, Result};

use super::{codec, Indexed, Table, Tree};
use crate::native::{Expr, Op};
use crate::record::Record;
use crate::scalar::{Kind as ScalarKind, Scalar};
use crate::schema::Kind;
use crate::stage::Wanted;
use crate::value::Value;

/// The most share of an index whose pages a read takes in place of every row's.
/// Reading by an index reads a page of rows for each row it finds, where a scan reads
/// each page once and in order, so an index pays only for a small share.
const SHARE: f64 = 0.2;

/// About how many rows a page has, to compare a table with one whose rows are counted.
const PAGE_ROWS: usize = 64;

/// How a read asks to find its rows, as `t:rows { index = ... }` gives it.
#[derive(Clone, Debug, PartialEq)]
pub enum Choice {
    /// By the index that takes the least share, or every row if none takes little.
    Auto,
    /// Every row.
    Scan,
    /// By the index of this name, which must be of use to the tests.
    Index(String),
}

/// How a read finds its rows.
#[derive(Debug)]
pub enum Plan {
    /// Every row, in key order, and why. With a partition, every row of that one.
    Scan(String, Option<usize>),
    Index(Lookup),
    Range(Range),
}

impl Plan {
    /// The partition whose rows alone the read takes, if a condition sets the field that
    /// divides the table equal to a value.
    pub fn only(&self) -> Option<usize> {
        match self {
            Plan::Scan(_, only) => *only,
            Plan::Index(lookup) => lookup.only,
            Plan::Range(range) => range.only,
        }
    }

    /// The share of the pages that a read by the plan takes; see the glossary.
    fn share(&self) -> f64 {
        let (pages, total) = match self {
            Plan::Scan(..) => (1, 1),
            Plan::Index(lookup) => (lookup.pages, lookup.total),
            Plan::Range(range) => (range.pages, range.total),
        };
        pages as f64 / total as f64
    }
}

/// The pages of the rows whose keys are from `lower` on, and before `upper` if there is
/// one; see `range` in the glossary.
#[derive(Debug)]
pub struct Range {
    lower: Vec<u8>,
    upper: Option<Vec<u8>>,
    /// The conditions the bounds come from, as a lambda writes them.
    conditions: Vec<String>,
    /// The pages of the rows within the bounds, and all of them.
    pages: usize,
    total: usize,
    /// See `Plan::only()`.
    only: Option<usize>,
}

impl Range {
    /// The least key the read takes, and the key before which it stops, if any.
    pub fn bounds(&self) -> (&[u8], Option<&[u8]>) {
        (&self.lower, self.upper.as_deref())
    }
}

/// The entries of an index that a read takes: those from `lower` on, and before
/// `upper` if there is one.
#[derive(Debug)]
pub struct Lookup {
    /// The index's place among the table's.
    index: usize,
    lower: Vec<u8>,
    upper: Option<Vec<u8>>,
    /// The conditions the bounds come from, as a lambda writes them.
    conditions: Vec<String>,
    /// Whether a condition sets each field of the index equal to a value.
    whole: bool,
    /// The pages of the index within the bounds, and all of its pages.
    pages: usize,
    total: usize,
    /// See `Plan::only()`.
    only: Option<usize>,
}

/// A comparison of a field with a constant; see the glossary.
struct Condition {
    field: String,
    /// `Eq`, `Lt`, `Le`, `Gt` or `Ge`, with the field on the left.
    op: Op,
    value: Value<'static>,
    shown: String,
}

impl Table {
    /// How a read with `tests` finds its rows, as `choice` asks.
    pub fn plan(&self, tests: &[Expr], choice: &Choice) -> Result<Plan> {
        let mut conjuncts = Vec::new();
        for test in tests {
            joined(test, &mut conjuncts);
        }
        let conditions: Vec<Condition> = conjuncts.iter().flat_map(|test| self.conditions(test)).collect();
        let only = self.only(&conditions);
        let usable = |at: usize| -> Option<Lookup> {
            let indexed = &self.indexes[at];
            if !filtered_in(indexed, &conjuncts, &conditions) {
                return None;
            }
            let (lower, upper, used, whole) = bounds(indexed, &conditions)?;
            let trees = self.taken(only).iter().map(|part| &part.indexes[at]);
            let (pages, total) = within(trees, &lower, upper.as_deref());
            Some(Lookup {
                index: at,
                lower,
                upper,
                conditions: used,
                whole,
                pages,
                total,
                only,
            })
        };
        let range = self.range(&conditions);
        match choice {
            Choice::Scan => Ok(Plan::Scan("the read asks for every row".to_string(), only)),
            Choice::Index(name) => {
                let Some(at) = self.indexes.iter().position(|indexed| indexed.index.name() == *name) else {
                    let names: Vec<String> = self.indexes.iter().map(|indexed| indexed.index.name()).collect();
                    match names.is_empty() {
                        true => bail!("{}: has no index, so none is called {name}", self.name),
                        false => bail!(
                            "{}: no index is called {name}; there are {}",
                            self.name,
                            names.join("; ")
                        ),
                    }
                };
                match usable(at) {
                    Some(lookup) => Ok(Plan::Index(lookup)),
                    None => bail!(
                        "{}: the index on {name} is of no use to the read, as no test it starts with compares {} with a value{}",
                        self.name,
                        self.indexes[at].index.fields[0],
                        match self.indexes[at].index.filter {
                            Some(_) => " and implies the index's where",
                            None => "",
                        }
                    ),
                }
            }
            Choice::Auto => {
                // The fewest pages, and of those, the index the most conditions narrow.
                let fewest = (0..self.indexes.len())
                    .filter_map(usable)
                    .min_by_key(|lookup| (lookup.pages, std::cmp::Reverse(lookup.conditions.len())));
                // A range is taken over an index unless the index's share is smaller, as a
                // range reads its pages in order and an index reads a page of rows for
                // each entry.
                let whole = range
                    .as_ref()
                    .filter(|range| range.pages >= range.total)
                    .map(|range| range.total);
                let range = range.filter(|range| range.pages < range.total);
                let share = |pages: usize, total: usize| pages as f64 / total as f64;
                match (range, fewest) {
                    (Some(range), Some(best)) if share(range.pages, range.total) <= share(best.pages, best.total) => {
                        Ok(Plan::Range(range))
                    }
                    (_, Some(best))
                        if (best.whole && self.indexes[best.index].index.unique)
                            || best.pages as f64 <= SHARE * best.total as f64 =>
                    {
                        Ok(Plan::Index(best))
                    }
                    (Some(range), _) => Ok(Plan::Range(range)),
                    (None, Some(best)) => Ok(Plan::Scan(
                        format!(
                            "the index on {} would read about {} of its {} pages",
                            self.indexes[best.index].index.name(),
                            best.pages,
                            best.total
                        ),
                        only,
                    )),
                    (None, None) => {
                        let why = match (whole, self.indexes.is_empty()) {
                            (Some(total), _) => format!("the range of keys would read all {total} of its pages"),
                            (None, true) => {
                                "no test it starts with narrows the key, and the table has no index".to_string()
                            }
                            (None, false) => {
                                "no test it starts with narrows the key or is of use to an index".to_string()
                            }
                        };
                        Ok(Plan::Scan(why, only))
                    }
                }
            }
        }
    }

    /// How a read finds the rows that have one of the keys `wanted` and may pass `tests`: a plan
    /// for each key, if all of them take less than `SHARE` of the pages.
    ///
    /// NOTE: the rows of a plan have to be tested for its key, as one may take in others.
    pub fn plans(&self, tests: &[Expr], wanted: &Wanted) -> Result<Option<Vec<Plan>>> {
        let width = wanted.places.len();
        let fields: Option<Vec<&str>> = wanted
            .places
            .iter()
            .map(|place| self.schema.fields.get(*place))
            .map(|field| {
                field
                    .filter(|(_, field)| matches!(field.kind, Kind::Integer))
                    .map(|(name, _)| &**name)
            })
            .collect();
        let total = self.size(None);
        let (Some(fields), true) = (fields, (wanted.keys.len() / width) as f64 <= SHARE * total as f64) else {
            return Ok(None);
        };
        let mut plans = Vec::new();
        let mut share = 0.0;
        for key in wanted.keys.chunks(width) {
            let equal = fields.iter().zip(key).map(|(field, value)| {
                Expr::Binary(
                    Op::Eq,
                    Box::new(Expr::Column(field.to_string())),
                    Box::new(Expr::Int(*value)),
                )
            });
            let tests: Vec<Expr> = tests.iter().cloned().chain(equal).collect();
            let plan = self.plan(&tests, &Choice::Auto)?;
            share += plan.share() * self.size(plan.only()) as f64 / total as f64;
            if share > SHARE {
                return Ok(None);
            }
            plans.push(plan);
        }
        Ok(Some(plans))
    }

    /// About how many rows a read with `tests` takes.
    pub fn estimate(&self, tests: &[Expr], choice: &Choice) -> Result<usize> {
        let plan = self.plan(tests, choice)?;
        let rows = (self.size(plan.only()) * PAGE_ROWS) as f64 * plan.share();
        Ok(rows as usize)
    }

    /// How many pages of rows the partition `only` has, or all of them.
    fn size(&self, only: Option<usize>) -> usize {
        let trees = self.taken(only).iter().map(|part| &part.rows);
        within(trees, &[], None).1
    }

    /// See `Plan::only()`.
    fn only(&self, conditions: &[Condition]) -> Option<usize> {
        let field = &self.schema.partition.as_ref()?.field;
        let (_, kind) = self.schema.fields.iter().find(|(name, _)| name == field)?;
        let equal = conditions
            .iter()
            .find(|condition| condition.field == *field && condition.op == Op::Eq)?;
        let mut bytes = Vec::new();
        codec::key(&mut bytes, &equal.value).ok()?;
        comparable(&kind.kind, &equal.value).then(|| self.part_for(&bytes))
    }

    /// The plan as `explain()` gives it, e.g.
    /// `orders by the index on customer: customer == "ann", about 1 of its 40 pages`.
    pub fn explain(&self, plan: &Plan) -> String {
        let name = match plan.only() {
            Some(_) => format!("{}, 1 of {} partitions", self.name, self.parts.len()),
            None => self.name.clone(),
        };
        match plan {
            Plan::Scan(why, _) => format!("{name}, every row, as {why}"),
            Plan::Index(lookup) => format!(
                "{name} by the index on {}: {}, about {} of its {} pages",
                self.indexes[lookup.index].index.name(),
                lookup.conditions.join(" and "),
                lookup.pages,
                lookup.total
            ),
            Plan::Range(range) => format!(
                "{name} by its key: {}, about {} of its {} pages",
                range.conditions.join(" and "),
                range.pages,
                range.total
            ),
        }
    }

    /// The range of keys that `conditions` give, if one is on the key's first field and
    /// `comparable()` takes it; see `range` in the glossary.
    fn range(&self, conditions: &[Condition]) -> Option<Range> {
        let mut prefix = Vec::new();
        let mut used = Vec::new();
        for field in &self.schema.key {
            let (_, kind) = self.schema.fields.iter().find(|(name, _)| name == field)?;
            let ours = || conditions.iter().filter(|condition| condition.field == *field);
            let ours = || ours().filter(|condition| comparable(&kind.kind, &condition.value));
            if let Some(condition) = ours().find(|condition| condition.op == Op::Eq) {
                codec::key(&mut prefix, &condition.value).ok()?;
                shown(&mut used, &condition.shown);
                continue;
            }
            let mut lower = prefix.clone();
            let mut upper = after(&prefix);
            let mut ranged = false;
            for condition in ours() {
                let mut bound = prefix.clone();
                codec::key(&mut bound, &condition.value).ok()?;
                match condition.op {
                    Op::Gt => lower = lower.max(after(&bound)?),
                    Op::Ge => lower = lower.max(bound),
                    Op::Lt => upper = lowest(upper, Some(bound)),
                    _ => upper = lowest(upper, after(&bound)),
                }
                shown(&mut used, &condition.shown);
                ranged = true;
            }
            if ranged {
                return Some(self.within(lower, upper, used, self.only(conditions)));
            }
            break;
        }
        if used.is_empty() {
            return None;
        }
        let upper = after(&prefix);
        Some(self.within(prefix, upper, used, self.only(conditions)))
    }

    /// The range from `lower` to `upper`, with how many pages it takes.
    fn within(&self, lower: Vec<u8>, upper: Option<Vec<u8>>, conditions: Vec<String>, only: Option<usize>) -> Range {
        let trees = self.taken(only).iter().map(|part| &part.rows);
        let (pages, total) = within(trees, &lower, upper.as_deref());
        Range {
            lower,
            upper,
            conditions,
            pages,
            total,
            only,
        }
    }

    /// Calls `each` with the fields of each row that `lookup` finds, in key order, as
    /// the table is when the call begins, until it gives false.
    pub fn lookup(&self, lookup: &Lookup, mut each: impl FnMut(&dyn Record) -> Result<bool>) -> Result<()> {
        let indexed = &self.indexes[lookup.index];
        // The versions of the index and of the rows are taken together, so that each
        // key the index gives is that of a row of the same version.
        let parts = self.taken(lookup.only);
        let held: Vec<_> = parts
            .iter()
            .map(|part| {
                let entries = part.indexes[lookup.index].pages.borrow().clone();
                (entries, part.rows.pages.borrow().clone())
            })
            .collect();
        let mut keys = Vec::new();
        let fields = indexed.index.fields.len();
        for (part, (entries, _)) in held.iter().enumerate() {
            parts[part].indexes[lookup.index].keys_from(entries, &lookup.lower, |key| {
                let within = lookup.upper.as_ref().is_none_or(|upper| key < upper.as_slice());
                if within {
                    let mut at = 0;
                    for _ in 0..fields {
                        at += codec::indexed_length(&key[at..])?;
                    }
                    keys.push((key[at..].to_vec(), part));
                }
                Ok(within)
            })?;
        }
        keys.sort_unstable();
        for (key, part) in keys {
            let Some((page, at)) = parts[part].rows.find(&held[part].1, &key)? else {
                bail!(
                    "{}: the index on {} names a row the table lacks",
                    self.name,
                    indexed.index.name()
                );
            };
            let mut values = Vec::with_capacity(self.schema.fields.len());
            self.values(page.entry(at), &mut values)?;
            if !each(&values)? {
                break;
            }
        }
        Ok(())
    }

    /// The conditions that `test` is, for a field whose values an index orders as the
    /// tests compare them; see `comparable()`. A float compared with a decimal
    /// or a 128-bit integer field is widened, as `widened()` describes.
    fn conditions(&self, test: &Expr) -> Vec<Condition> {
        self.condition(test)
            .map_or_else(Vec::new, |(condition, kind)| match kind {
                Kind::Scalar(ScalarKind::Decimal | ScalarKind::Int128) => widened(condition),
                _ => vec![condition],
            })
    }

    /// The condition that `test` is, with the kind of its field.
    fn condition(&self, test: &Expr) -> Option<(Condition, &Kind)> {
        let Expr::Binary(op, left, right) = test else {
            return None;
        };
        let (field, constant, op) = match (&**left, &**right) {
            (Expr::Column(field), constant) => (field, constant, *op),
            (constant, Expr::Column(field)) => (
                field,
                constant,
                match op {
                    Op::Lt => Op::Gt,
                    Op::Le => Op::Ge,
                    Op::Gt => Op::Lt,
                    Op::Ge => Op::Le,
                    op => *op,
                },
            ),
            _ => return None,
        };
        // A field with the name of a maker hides it; see `Expr::Made`.
        let constant = match constant {
            Expr::Made(inner, makers) if makers.iter().all(|name| self.layout.position(name).is_none()) => inner,
            constant => constant,
        };
        let value = match constant {
            Expr::Int(int) => Value::Int(*int),
            Expr::Float(float) => Value::Float(*float),
            Expr::Text(text) => Value::Str(text.clone().into()),
            Expr::Bool(bool) => Value::Bool(*bool),
            Expr::Nil => Value::Null,
            Expr::Scalar(scalar) => Value::Scalar(scalar.clone()),
            Expr::Negate(inner) => match &**inner {
                Expr::Int(int) => Value::Int(int.checked_neg()?),
                Expr::Float(float) => Value::Float(-float),
                _ => return None,
            },
            _ => return None,
        };
        let (_, kind) = self.schema.fields.iter().find(|(name, _)| name == field)?;
        let fits = match (&kind.kind, &value) {
            (_, Value::Null) => op == Op::Eq,
            (kind, value) => comparable(kind, value),
        };
        let condition = Condition {
            field: field.clone(),
            op,
            value,
            shown: test.to_string(),
        };
        (fits && matches!(op, Op::Eq | Op::Lt | Op::Le | Op::Gt | Op::Ge)).then_some((condition, &kind.kind))
    }
}

/// How many pages of `trees` hold keys from `lower` on, and before `upper` if there is one, and
/// how many there are; see `Tree::within()`.
fn within<'t>(trees: impl Iterator<Item = &'t Tree>, lower: &[u8], upper: Option<&[u8]>) -> (usize, usize) {
    trees
        .map(|tree| tree.within(lower, upper))
        .fold((0, 0), |(pages, total), (some, all)| (pages + some, total + all))
}

/// Whether `codec::key()` orders `value` among the values of a field of `kind` as a test
/// that compares them does, so that a range of values is a range of keys. Nil is not, as
/// no key holds it.
fn comparable(kind: &Kind, value: &Value<'_>) -> bool {
    let exact = matches!(
        kind,
        Kind::Integer | Kind::Scalar(ScalarKind::Decimal | ScalarKind::Int128)
    );
    match (kind, value) {
        (kind, Value::Int(_) | Value::Float(_)) => exact || matches!(kind, Kind::Number),
        // A float is compared with one of these as the float nearest it, so the order
        // differs from that of the keys for a field that holds floats.
        (_, Value::Scalar(Scalar::Decimal(_) | Scalar::Int128(_))) => exact,
        (Kind::Text, Value::Str(_)) | (Kind::Boolean, Value::Bool(_)) => true,
        (Kind::Scalar(kind), Value::Scalar(scalar)) => kind.self_ordered() && scalar.kind() == *kind,
        _ => false,
    }
}

/// `condition`, with a float widened to the floats either side of it, e.g. `n < 1.5`
/// to `n <= 1.5000000000000002`, which takes in more rows but none fewer. A decimal
/// or a 128-bit integer is compared with a float as the float nearest it, so the
/// decimals `0.1` and `0.10000000000000001` both equal the float `0.1`, though
/// `codec::key()` orders them apart. A comparison with NaN gives no condition, as no
/// row passes it.
fn widened(condition: Condition) -> Vec<Condition> {
    let Value::Float(float) = condition.value else {
        return vec![condition];
    };
    if float.is_nan() {
        return Vec::new();
    }
    let at = |op: Op, value: f64| Condition {
        field: condition.field.clone(),
        op,
        value: Value::Float(value),
        shown: condition.shown.clone(),
    };
    match condition.op {
        Op::Gt | Op::Ge => vec![at(Op::Ge, float.next_down())],
        Op::Lt | Op::Le => vec![at(Op::Le, float.next_up())],
        _ => vec![at(Op::Ge, float.next_down()), at(Op::Le, float.next_up())],
    }
}

/// Adds `shown` to `used` unless it is the last there, as a condition `widened()`
/// makes two of is shown once.
fn shown(used: &mut Vec<String>, shown: &str) {
    if used.last().is_none_or(|last| last != shown) {
        used.push(shown.to_string());
    }
}

/// Adds the parts of `test` joined by `and` to `conjuncts`.
fn joined<'e>(test: &'e Expr, conjuncts: &mut Vec<&'e Expr>) {
    match test {
        Expr::Binary(Op::And, left, right) => {
            joined(left, conjuncts);
            joined(right, conjuncts);
        }
        test => conjuncts.push(test),
    }
}

/// Whether every row that passes the tests is one that `indexed` holds: it holds every
/// row, or its `where` is one of the tests, or its `where` is that a field is not nil
/// and a condition compares that field with a value that is not nil.
fn filtered_in(indexed: &Indexed, conjuncts: &[&Expr], conditions: &[Condition]) -> bool {
    let Some(filter) = &indexed.index.filter else {
        return true;
    };
    if conjuncts.contains(&filter) {
        return true;
    }
    let not_nil = match filter {
        Expr::Binary(Op::Ne, left, right) => match (&**left, &**right) {
            (Expr::Column(field), Expr::Nil) | (Expr::Nil, Expr::Column(field)) => Some(field),
            _ => None,
        },
        Expr::Not(inner) => match &**inner {
            Expr::Binary(Op::Eq, left, right) => match (&**left, &**right) {
                (Expr::Column(field), Expr::Nil) | (Expr::Nil, Expr::Column(field)) => Some(field),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    not_nil.is_some_and(|field| {
        conditions
            .iter()
            .any(|condition| condition.field == *field && condition.value != Value::Null)
    })
}

/// The bounds of the entries of `indexed` that `conditions` take, the conditions they
/// come from, and whether every field of the index is set equal to a value: equal
/// values for the index's first fields, then a range for the next. `None` if no
/// condition is on the first field. The lower bound is included, and the upper
/// excluded.
fn bounds(indexed: &Indexed, conditions: &[Condition]) -> Option<Bounds> {
    let mut prefix = Vec::new();
    let mut used = Vec::new();
    for field in &indexed.index.fields {
        if let Some(equal) = conditions
            .iter()
            .find(|condition| condition.field == *field && condition.op == Op::Eq)
        {
            codec::indexed(&mut prefix, &equal.value).ok()?;
            shown(&mut used, &equal.shown);
            continue;
        }
        let ranges: Vec<&Condition> = conditions
            .iter()
            .filter(|condition| condition.field == *field && condition.op != Op::Eq)
            .collect();
        if ranges.is_empty() {
            break;
        }
        // A comparison is false for a null, so the range starts after the nulls, whose
        // tag is 0.
        let mut lower = [prefix.as_slice(), &[1]].concat();
        let mut upper = after(&prefix);
        for range in ranges {
            let mut bound = prefix.clone();
            codec::indexed(&mut bound, &range.value).ok()?;
            match range.op {
                Op::Gt => lower = lower.max(after(&bound).expect("a value's bytes start with a tag below 255")),
                Op::Ge => lower = lower.max(bound),
                Op::Lt => upper = lowest(upper, Some(bound)),
                _ => upper = lowest(upper, after(&bound)),
            }
            shown(&mut used, &range.shown);
        }
        return Some((lower, upper, used, false));
    }
    if used.is_empty() {
        return None;
    }
    let upper = after(&prefix);
    let whole = used.len() == indexed.index.fields.len();
    Some((prefix, upper, used, whole))
}

/// What `bounds()` gives.
type Bounds = (Vec<u8>, Option<Vec<u8>>, Vec<String>, bool);

/// The least key after every key that starts with `prefix`: `prefix` with its last
/// byte below 255 one more, and the bytes after it gone. `None` if every byte is 255.
fn after(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut next = prefix.to_vec();
    while let Some(last) = next.pop() {
        if last < 255 {
            next.push(last + 1);
            return Some(next);
        }
    }
    None
}

/// The lower of two upper bounds, where `None` is no bound.
fn lowest(a: Option<Vec<u8>>, b: Option<Vec<u8>>) -> Option<Vec<u8>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;
    use std::sync::Arc;

    use super::*;
    use crate::scalar;
    use crate::schema::{Index, Schema, Type};
    use crate::store::{Durability, Put, Store};

    /// How `a` compares with `b`, as Lua compares them, or `None` where Lua refuses to.
    fn compared(a: &Value<'_>, b: &Value<'_>) -> Option<Ordering> {
        match (a, b) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::Int(a), Value::Float(b)) if !b.is_nan() => Some(crate::group::int_float(*a, *b)),
            (Value::Float(a), Value::Int(b)) if !a.is_nan() => Some(crate::group::int_float(*b, *a).reverse()),
            (Value::Str(a), Value::Str(b)) => Some(a.as_bytes().cmp(b.as_bytes())),
            _ => None,
        }
    }

    /// Whether a row whose field is `value` passes `op` with `constant`, as Lua finds.
    fn passes(value: &Value<'_>, op: Op, constant: &Value<'_>) -> bool {
        match (value, constant, op) {
            (Value::Null, Value::Null, Op::Eq) => true,
            (Value::Null, _, _) | (_, Value::Null, _) => false,
            _ => match (compared(value, constant), op) {
                (Some(order), Op::Eq) => order == Ordering::Equal,
                (Some(order), Op::Lt) => order == Ordering::Less,
                (Some(order), Op::Le) => order != Ordering::Greater,
                (Some(order), Op::Gt) => order == Ordering::Greater,
                (Some(order), Op::Ge) => order != Ordering::Less,
                _ => false,
            },
        }
    }

    /// A read by any index of use to random conditions finds every row that passes
    /// them, once each and in key order, through integers and floats of the same
    /// values, nulls, text that shares its start, and composite and filtered indexes.
    #[test]
    fn a_read_by_an_index_finds_every_row_that_passes() {
        let number = |filter: Option<Expr>, fields: &[&str]| Index {
            fields: fields.iter().map(|field| field.to_string()).collect(),
            unique: false,
            filter,
        };
        let not_nil = Expr::Binary(Op::Ne, Box::new(Expr::Column("t".to_string())), Box::new(Expr::Nil));
        let optional = |kind: Kind| Type {
            optional: true,
            ..Type::new(kind)
        };
        let schema = Arc::new(Schema {
            fields: vec![
                ("id".to_string(), Type::new(Kind::Integer)),
                ("n".to_string(), optional(Kind::Number)),
                ("t".to_string(), optional(Kind::Text)),
            ],
            key: vec!["id".to_string()],
            indexes: vec![
                number(None, &["n"]),
                number(None, &["t", "n"]),
                number(Some(not_nil.clone()), &["t"]),
            ],
            ..Schema::default()
        });
        let store = Store::open(None, Durability::None).unwrap();
        let table = store.table("t", schema).unwrap();
        let mut seed = 5u64;
        let mut random = |below: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % below
        };
        let value = |random: &mut dyn FnMut(u64) -> u64, text: bool| -> Value<'static> {
            match (text, random(6)) {
                (_, 0) => Value::Null,
                (false, 1) => Value::Float(random(20) as f64 - 10.0 + 0.5),
                (false, 2) => Value::Float(random(20) as f64 - 10.0),
                (false, _) => Value::Int(random(20) as i64 - 10),
                (true, _) => Value::Str(["", "a", "ab", "a\0", "b", "ba", "c"][random(7) as usize].into()),
            }
        };
        let mut rows = Vec::new();
        store
            .transaction(|| {
                for id in 0..400 {
                    let row: Vec<Value<'static>> =
                        vec![Value::Int(id), value(&mut random, false), value(&mut random, true)];
                    store.put(&table, row.clone().into(), Put::Insert)?;
                    rows.push(row);
                }
                Ok(())
            })
            .unwrap();
        let constant = |value: &Value<'_>| match value {
            Value::Null => Expr::Nil,
            Value::Int(int) if *int < 0 => Expr::Negate(Box::new(Expr::Int(-int))),
            Value::Int(int) => Expr::Int(*int),
            Value::Float(float) if *float < 0.0 => Expr::Negate(Box::new(Expr::Float(-float))),
            Value::Float(float) => Expr::Float(*float),
            Value::Str(text) => Expr::Text(text.to_string()),
            _ => unreachable!("only those are made"),
        };
        let ops = [Op::Eq, Op::Lt, Op::Le, Op::Gt, Op::Ge];
        let mut used = 0;
        for case in 0..600 {
            let conditions: Vec<(usize, Op, Value<'static>)> = (0..1 + random(3))
                .map(|_| {
                    let field = 1 + random(2) as usize;
                    let op = ops[random(5) as usize];
                    let mut value = value(&mut random, field == 2);
                    if op != Op::Eq && value == Value::Null {
                        value = Value::Int(0);
                    }
                    (field, op, value)
                })
                .collect();
            let names = ["id", "n", "t"];
            let mut tests: Vec<Expr> = conditions
                .iter()
                .map(|(field, op, value)| {
                    let column = Box::new(Expr::Column(names[*field].to_string()));
                    match random(2) {
                        0 => Expr::Binary(*op, column, Box::new(constant(value))),
                        _ => {
                            let flipped = match op {
                                Op::Lt => Op::Gt,
                                Op::Le => Op::Ge,
                                Op::Gt => Op::Lt,
                                Op::Ge => Op::Le,
                                op => *op,
                            };
                            Expr::Binary(flipped, Box::new(constant(value)), column)
                        }
                    }
                })
                .collect();
            if random(4) == 0 {
                tests.push(not_nil.clone());
            }
            let wanted: Vec<i64> = rows
                .iter()
                .filter(|row| {
                    conditions
                        .iter()
                        .all(|(field, op, value)| passes(&row[*field], *op, value))
                })
                .map(|row| match row[0] {
                    Value::Int(id) => id,
                    _ => unreachable!("an id is an integer"),
                })
                .collect();
            let mut choices = vec![Choice::Auto, Choice::Scan];
            choices.extend(["n", "t, n", "t"].map(|name| Choice::Index(name.to_string())));
            for choice in choices {
                let Ok(plan) = table.plan(&tests, &choice) else {
                    continue;
                };
                let Plan::Index(lookup) = plan else {
                    continue;
                };
                used += 1;
                let mut found = Vec::new();
                table
                    .lookup(&lookup, |record| {
                        let Value::Int(id) = record.get(0) else {
                            panic!("an id is an integer")
                        };
                        found.push(id);
                        Ok(true)
                    })
                    .unwrap();
                assert!(
                    found.is_sorted() && found.windows(2).all(|pair| pair[0] != pair[1]),
                    "case {case}"
                );
                let missing: Vec<&i64> = wanted.iter().filter(|id| !found.contains(id)).collect();
                assert!(
                    missing.is_empty(),
                    "case {case}: {} by {choice:?} misses {missing:?}",
                    tests.iter().map(ToString::to_string).collect::<Vec<_>>().join(" and ")
                );
            }
        }
        assert!(used > 600, "indexes were used {used} times");
    }

    /// A read by a range of keys that random conditions give takes in every row that
    /// passes them, once each and in key order, for an integer key and for a key of
    /// text then an integer, through floats compared with integers.
    #[test]
    fn a_read_by_a_range_of_keys_takes_every_row_that_passes() {
        let schema = |key: &[&str]| {
            Arc::new(Schema {
                fields: vec![
                    ("t".to_string(), Type::new(Kind::Text)),
                    ("id".to_string(), Type::new(Kind::Integer)),
                ],
                key: key.iter().map(|field| field.to_string()).collect(),
                ..Schema::default()
            })
        };
        let store = Store::open(None, Durability::None).unwrap();
        let tables = [
            store.table("single", schema(&["id"])).unwrap(),
            store.table("composite", schema(&["t", "id"])).unwrap(),
        ];
        let texts = ["", "a", "ab", "a\0", "b", "ba", "c"];
        let mut rows = Vec::new();
        store
            .transaction(|| {
                for id in -600..600i64 {
                    let text = texts[id.rem_euclid(7) as usize];
                    let row: Vec<Value<'static>> = vec![Value::Str(text.into()), Value::Int(id)];
                    for table in &tables {
                        store.put(table, row.clone().into(), Put::Insert)?;
                    }
                    rows.push(row);
                }
                Ok(())
            })
            .unwrap();
        let mut seed = 11u64;
        let mut random = |below: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % below
        };
        let ops = [Op::Eq, Op::Lt, Op::Le, Op::Gt, Op::Ge];
        let mut ranged = 0;
        for case in 0..800 {
            let conditions: Vec<(usize, Op, Value<'static>)> = (0..1 + random(3))
                .map(|_| {
                    let field = random(2) as usize;
                    let op = ops[random(5) as usize];
                    let value = match (field, random(3)) {
                        (0, _) => Value::Str(texts[random(7) as usize].into()),
                        (_, 0) => Value::Float(random(1400) as f64 - 700.0 + 0.5),
                        (_, 1) => Value::Float(random(1400) as f64 - 700.0),
                        _ => Value::Int(random(1400) as i64 - 700),
                    };
                    (field, op, value)
                })
                .collect();
            let tests: Vec<Expr> = conditions
                .iter()
                .map(|(field, op, value)| {
                    let constant = match value {
                        Value::Int(int) if *int < 0 => Expr::Negate(Box::new(Expr::Int(-int))),
                        Value::Int(int) => Expr::Int(*int),
                        Value::Float(float) if *float < 0.0 => Expr::Negate(Box::new(Expr::Float(-float))),
                        Value::Float(float) => Expr::Float(*float),
                        Value::Str(text) => Expr::Text(text.to_string()),
                        _ => unreachable!("only those are made"),
                    };
                    let column = Box::new(Expr::Column(["t", "id"][*field].to_string()));
                    Expr::Binary(*op, column, Box::new(constant))
                })
                .collect();
            let wanted: Vec<&Vec<Value<'static>>> = rows
                .iter()
                .filter(|row| {
                    conditions
                        .iter()
                        .all(|(field, op, value)| passes(&row[*field], *op, value))
                })
                .collect();
            for table in &tables {
                let Plan::Range(range) = table.plan(&tests, &Choice::Auto).unwrap() else {
                    continue;
                };
                ranged += 1;
                let (lower, upper) = range.bounds();
                let mut found: Vec<(Vec<u8>, Vec<Value<'static>>)> = Vec::new();
                table
                    .pages_within(range.only, lower, upper, |columns| {
                        for row in 0..columns.rows() {
                            let record = columns.row(row);
                            let values: Vec<Value<'static>> = (0..2).map(|at| record.get(at).owned()).collect();
                            found.push((table.key(&values).unwrap(), values));
                        }
                        Ok(true)
                    })
                    .unwrap();
                assert!(
                    found.windows(2).all(|pair| pair[0].0 < pair[1].0),
                    "case {case}: {} gives rows out of key order",
                    table.name
                );
                let missing: Vec<&&Vec<Value<'static>>> = wanted
                    .iter()
                    .filter(|row| !found.iter().any(|(_, values)| values == **row))
                    .collect();
                assert!(
                    missing.is_empty(),
                    "case {case}: {} by {} misses {missing:?}",
                    table.name,
                    tests.iter().map(ToString::to_string).collect::<Vec<_>>().join(" and ")
                );
            }
        }
        assert!(ranged > 250, "ranges were read {ranged} times");
    }

    /// A read by a range of decimal keys takes in every row that passes conditions
    /// with integers and floats, as `scalar::compare()` orders them, among decimals
    /// that a float cannot hold, such as `0.10000000000000001`.
    #[test]
    fn a_read_by_a_range_of_decimal_keys_takes_every_row_that_passes() {
        let schema = Arc::new(Schema {
            fields: vec![
                ("d".to_string(), Type::new(Kind::Scalar(scalar::Kind::Decimal))),
                ("pad".to_string(), Type::new(Kind::Text)),
            ],
            key: vec!["d".to_string()],
            ..Schema::default()
        });
        let store = Store::open(None, Durability::None).unwrap();
        let table = store.table("decimals", schema).unwrap();
        let decimal =
            |text: &str| scalar::convert(scalar::Kind::Decimal, &Value::Str(text.to_string().into())).unwrap();
        let mut texts: Vec<String> = (-400..400)
            .map(|eighths: i64| format!("{}", eighths as f64 / 8.0))
            .collect();
        for near in ["0.1", "0.3", "-0.7", "2.675"] {
            texts.push(format!("{near}0000000000000001"));
            texts.push(format!("{near}9999999999999999"));
        }
        texts.push("0.30000000000000004".to_string());
        texts.push("0.09999999999999999".to_string());
        let rows: Vec<Value<'static>> = texts.iter().map(|text| decimal(text)).collect();
        store
            .transaction(|| {
                for row in &rows {
                    let pad = Value::Str("x".repeat(500).into());
                    store.put(&table, vec![row.clone(), pad].into(), Put::Insert)?;
                }
                Ok(())
            })
            .unwrap();
        let constants = [0.1, 0.3, 0.30000000000000004, -0.7, 2.675, 0.125, -3.5, 7.0];
        let ops = [Op::Eq, Op::Lt, Op::Le, Op::Gt, Op::Ge];
        let mut ranged = 0;
        for (at, constant) in constants.iter().enumerate() {
            for op in ops {
                for value in [Value::Float(*constant), Value::Int(at as i64 - 4)] {
                    let expr = match value {
                        Value::Float(float) if float < 0.0 => Expr::Negate(Box::new(Expr::Float(-float))),
                        Value::Float(float) => Expr::Float(float),
                        Value::Int(int) if int < 0 => Expr::Negate(Box::new(Expr::Int(-int))),
                        Value::Int(int) => Expr::Int(int),
                        _ => unreachable!("only those are made"),
                    };
                    let tests = vec![Expr::Binary(
                        op,
                        Box::new(Expr::Column("d".to_string())),
                        Box::new(expr),
                    )];
                    let Plan::Range(range) = table.plan(&tests, &Choice::Auto).unwrap() else {
                        continue;
                    };
                    ranged += 1;
                    let (lower, upper) = range.bounds();
                    // The bounds are checked rather than the pages read, as a page that
                    // holds a bound may hold the rows either side of it.
                    let within = |row: &Value<'static>| {
                        let key = table.key(&[row.clone(), Value::Null]).unwrap();
                        key.as_slice() >= lower && upper.is_none_or(|upper| key.as_slice() < upper)
                    };
                    for row in &rows {
                        let order = scalar::compare(row, &value).unwrap().unwrap();
                        let passes = match op {
                            Op::Eq => order.is_eq(),
                            Op::Lt => order.is_lt(),
                            Op::Le => order.is_le(),
                            Op::Gt => order.is_gt(),
                            _ => order.is_ge(),
                        };
                        assert!(!passes || within(row), "d {op:?} {value:?} misses {row:?}");
                    }
                }
            }
        }
        assert!(ranged > 40, "ranges were read {ranged} times");
    }

    /// The range of keys that a comparison with a scalar gives holds every row that
    /// passes it, as `scalar::compare()` orders them, for each kind of key that a scalar
    /// is compared with.
    #[test]
    fn a_read_by_a_range_of_scalar_keys_takes_every_row_that_passes() {
        use scalar::Kind as Of;
        let made = |kind: Of, text: String| match kind {
            Of::Bytes => Value::Scalar(Scalar::Bytes(text.into_bytes())),
            kind => scalar::convert(kind, &Value::Str(text.into())).unwrap(),
        };
        type Text = fn(i64) -> String;
        let cases: [(Kind, Of, Text); 12] = [
            (Kind::Scalar(Of::Date), Of::Date, |at| {
                format!("{:04}-{:02}-{:02}", 1960 + at / 48, 1 + at / 4 % 12, 1 + at % 4 * 9)
            }),
            (Kind::Scalar(Of::DateTime), Of::DateTime, |at| {
                format!("1969-12-{:02}T{:02}:30:00.5", 1 + at / 24, at % 24)
            }),
            (Kind::Scalar(Of::Timestamp), Of::Timestamp, |at| {
                format!("1969-12-{:02}T{:02}:30:00.000000001Z", 1 + at / 24, at % 24)
            }),
            (Kind::Scalar(Of::Time), Of::Time, |at| {
                format!("{:02}:{:02}:00", at / 60, at % 60)
            }),
            (Kind::Scalar(Of::Duration), Of::Duration, |at| format!("{}s", at - 300)),
            (Kind::Scalar(Of::Uuid), Of::Uuid, |at| {
                format!("{:032x}", (at as u128) << 115 | 7)
            }),
            (Kind::Scalar(Of::Ip), Of::Ip, |at| match at % 3 {
                0 => format!("10.{}.{}.0/24", at / 256, at % 256),
                1 => format!("10.{}.{}.0", at / 256, at % 256),
                _ => format!("::{at:x}"),
            }),
            (Kind::Scalar(Of::Bytes), Of::Bytes, |at| {
                format!("{}\0{}", "a".repeat(at as usize % 7), at / 7)
            }),
            (Kind::Scalar(Of::Decimal), Of::Decimal, |at| {
                format!("{}.{:020}", at - 300, at)
            }),
            (Kind::Scalar(Of::Int128), Of::Int128, |at| {
                format!("{}", i128::from(at - 300) * (1 << 80))
            }),
            (Kind::Scalar(Of::Int128), Of::Decimal, |at| {
                format!("{}.5", i128::from(at - 300) * (1 << 80))
            }),
            (Kind::Integer, Of::Decimal, |at| format!("{}.5", at - 300)),
        ];
        let store = Store::open(None, Durability::None).unwrap();
        for (case, (field, constants, text)) in cases.into_iter().enumerate() {
            let schema = Arc::new(Schema {
                fields: vec![
                    ("k".to_string(), Type::new(field.clone())),
                    ("pad".to_string(), Type::new(Kind::Text)),
                ],
                key: vec!["k".to_string()],
                ..Schema::default()
            });
            let table = store.table(&format!("case{case}"), schema).unwrap();
            let rows: Vec<Value<'static>> = (0..600)
                .map(|at| match &field {
                    Kind::Integer => Value::Int(at - 300),
                    Kind::Scalar(kind) if *kind != constants => {
                        Value::Scalar(Scalar::Int128(i128::from(at - 300) * (1 << 80)))
                    }
                    _ => made(constants, text(at)),
                })
                .collect();
            store
                .transaction(|| {
                    for row in &rows {
                        let pad = Value::Str("x".repeat(500).into());
                        store.put(&table, vec![row.clone(), pad].into(), Put::Insert)?;
                    }
                    Ok(())
                })
                .unwrap();
            let mut ranged = 0;
            for constant in (0..600).step_by(37).map(|at| made(constants, text(at))) {
                let Value::Scalar(scalar) = &constant else {
                    unreachable!("only scalars are made");
                };
                for op in [Op::Eq, Op::Lt, Op::Le, Op::Gt, Op::Ge] {
                    let column = Box::new(Expr::Column("k".to_string()));
                    let tests = vec![Expr::Binary(op, column, Box::new(Expr::Scalar(scalar.clone())))];
                    let Plan::Range(range) = table.plan(&tests, &Choice::Auto).unwrap() else {
                        continue;
                    };
                    ranged += 1;
                    let (lower, upper) = range.bounds();
                    for row in &rows {
                        let key = table.key(&[row.clone(), Value::Null]).unwrap();
                        let within = key.as_slice() >= lower && upper.is_none_or(|upper| key.as_slice() < upper);
                        let order = scalar::compare(row, &constant).unwrap().unwrap();
                        let passes = match op {
                            Op::Eq => order.is_eq(),
                            Op::Lt => order.is_lt(),
                            Op::Le => order.is_le(),
                            Op::Gt => order.is_gt(),
                            _ => order.is_ge(),
                        };
                        assert_eq!(passes, within, "{field:?} {op:?} {constant:?} for {row:?}");
                    }
                }
            }
            assert!(ranged > 50, "{field:?}: ranges were read {ranged} times");
        }
    }
}

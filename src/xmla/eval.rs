//! Evaluates a `SELECT` over a cube and writes its answer as an MDDataSet: the axes, each
//! a list of tuples of members, and the cells, one for each tuple of every axis taken
//! together, by ordinal.
//!
//! Glossary:
//!   coordinate  the members of a cell's tuples that are not `All`, which pick its facts
//!   pattern     the hierarchies of a cell's coordinate. The cells of one pattern are
//!               the groups of the facts by those hierarchies' keys, so one scan of the
//!               facts fills every pattern
//!   filter      the keys a hierarchy is kept to, by the subselects and the `WHERE`
//!   unknown     the member of a hierarchy for facts with no key; see `model`. A tuple
//!               with it is left out when its cells are empty, as if `NON EMPTY` said so

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use anyhow::{anyhow, bail, Result};

use super::mdx::{self, Expr, Segment};
use super::model::{key_of, Cube, Facts};
use super::xml::escape;
use crate::group::Accumulator;
use crate::value::Value;

/// The hierarchy of the measures, which `Member::hierarchy()` gives for a measure.
const MEASURES: usize = usize::MAX;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Member {
    /// The `All` member of a hierarchy, by its place in `Cube::hierarchies()`.
    All(usize),
    Key(usize, String),
    Unknown(usize),
    /// A measure, by its place in `Cube::measures`.
    Measure(usize),
}

impl Member {
    fn hierarchy(&self) -> usize {
        match self {
            Member::All(hierarchy) | Member::Key(hierarchy, _) | Member::Unknown(hierarchy) => *hierarchy,
            Member::Measure(_) => MEASURES,
        }
    }
}

type Tuple = Vec<Member>;
type Set = Vec<Tuple>;

/// What an expression gives.
enum Got {
    Set(Set),
    Member(Member),
    Tuple(Tuple),
    Hierarchy(usize),
    /// A hierarchy's level: 0 for `(All)`, 1 for its values.
    Level(usize, u32),
    Dimension(usize),
    Number(f64),
    Word,
    Empty,
}

/// The keys a hierarchy is kept to; none is the unknown member's.
type Filters = HashMap<usize, HashSet<Option<String>>>;

/// The keys of a cell's coordinate, one for each hierarchy of its pattern.
type Key = Vec<Option<String>>;

/// The measure and coordinate of a cell, as hierarchies and their keys.
type Wanted = (usize, Vec<(usize, Option<String>)>);

struct Context<'a> {
    cube: &'a Cube,
    facts: &'a dyn Facts,
    keys: RefCell<HashMap<usize, Rc<Vec<String>>>>,
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl<'a> Context<'a> {
    fn hierarchy(&self, at: usize) -> &'a super::model::Hierarchy {
        self.cube
            .hierarchies()
            .nth(at)
            .expect("a member's hierarchy is the cube's")
    }

    /// The keys of the members of the hierarchy at `at`, read once.
    fn keys(&self, at: usize) -> Result<Rc<Vec<String>>> {
        if let Some(keys) = self.keys.borrow().get(&at) {
            return Ok(keys.clone());
        }
        let keys = Rc::new(self.facts.members(self.cube, self.hierarchy(at))?);
        self.keys.borrow_mut().insert(at, keys.clone());
        Ok(keys)
    }

    /// The members of a level, the unknown one last.
    fn level(&self, at: usize, level: u32) -> Result<Vec<Member>> {
        if at == MEASURES {
            return Ok((0..self.cube.measures.len()).map(Member::Measure).collect());
        }
        if level == 0 {
            return Ok(vec![Member::All(at)]);
        }
        let mut members: Vec<Member> = self.keys(at)?.iter().map(|key| Member::Key(at, key.clone())).collect();
        members.push(Member::Unknown(at));
        Ok(members)
    }

    fn children(&self, member: &Member) -> Result<Vec<Member>> {
        match member {
            Member::All(at) => self.level(*at, 1),
            _ => Ok(Vec::new()),
        }
    }

    fn default_member(&self, at: usize) -> Member {
        match at {
            MEASURES => Member::Measure(0),
            at => Member::All(at),
        }
    }

    /// The order of members within their hierarchy: `All`, then the keys in the order
    /// of `Facts::members()`, then the unknown member.
    fn rank(&self, member: &Member) -> (u32, usize) {
        match member {
            Member::All(_) => (0, 0),
            Member::Measure(at) => (0, *at),
            Member::Key(at, key) => {
                let keys = self.keys(*at).unwrap_or_default();
                (1, keys.iter().position(|known| known == key).unwrap_or(keys.len()))
            }
            Member::Unknown(_) => (2, 0),
        }
    }

    fn resolve(&self, segments: &[Segment]) -> Result<Got> {
        let shown = || {
            segments
                .iter()
                .map(|segment| match segment {
                    Segment::Name(name) => super::model::bracket(name),
                    Segment::Key(key) => format!("&{}", super::model::bracket(key)),
                })
                .collect::<Vec<_>>()
                .join(".")
        };
        let Some(Segment::Name(first)) = segments.first() else {
            bail!("{} names nothing in the cube", shown());
        };
        if same(first, "Measures") {
            return match &segments[1..] {
                [] => Ok(Got::Hierarchy(MEASURES)),
                [Segment::Name(level)] if same(level, "MeasuresLevel") => Ok(Got::Level(MEASURES, 0)),
                [Segment::Name(name)] => self
                    .cube
                    .measures
                    .iter()
                    .position(|measure| same(&measure.name, name))
                    .map(|at| Got::Member(Member::Measure(at)))
                    .ok_or_else(|| anyhow!("the cube has no measure called {name}")),
                _ => bail!("{} names nothing in the cube", shown()),
            };
        }
        let Some(dimension) = self
            .cube
            .dimensions
            .iter()
            .position(|dimension| same(&dimension.name, first))
        else {
            bail!("the cube has no dimension called {first}");
        };
        let mut rest = &segments[1..];
        if rest.is_empty() {
            return Ok(Got::Dimension(dimension));
        }
        let before: usize = self.cube.dimensions[..dimension]
            .iter()
            .map(|dimension| dimension.hierarchies.len())
            .sum();
        let hierarchies = &self.cube.dimensions[dimension].hierarchies;
        let named = match &rest[0] {
            Segment::Name(name) => hierarchies.iter().position(|hierarchy| same(&hierarchy.name, name)),
            Segment::Key(_) => None,
        };
        let at = match named {
            Some(at) => {
                rest = &rest[1..];
                before + at
            }
            None if hierarchies.len() == 1 => before,
            None => bail!("{} names no hierarchy of the dimension {first}", shown()),
        };
        let hierarchy = self.hierarchy(at);
        let member = |segment: &Segment| match segment {
            Segment::Key(key) => Member::Key(at, key.clone()),
            Segment::Name(name) if same(name, "All") => Member::All(at),
            Segment::Name(name) if same(name, "Unknown") => Member::Unknown(at),
            Segment::Name(name) => Member::Key(at, name.clone()),
        };
        match rest {
            [] => Ok(Got::Hierarchy(at)),
            [Segment::Name(level)] if same(level, "(All)") => Ok(Got::Level(at, 0)),
            [Segment::Name(level)] if same(level, &hierarchy.name) => Ok(Got::Level(at, 1)),
            [Segment::Name(level), segment] if same(level, "(All)") || same(level, &hierarchy.name) => {
                Ok(Got::Member(member(segment)))
            }
            [segment] => Ok(Got::Member(member(segment))),
            _ => bail!("{} names nothing in the cube", shown()),
        }
    }

    /// The set that `got` is, or stands for.
    fn set(&self, got: Got) -> Result<Set> {
        match got {
            Got::Set(set) => Ok(set),
            Got::Member(member) => Ok(vec![vec![member]]),
            Got::Tuple(tuple) => Ok(vec![tuple]),
            Got::Level(at, level) => Ok(self.level(at, level)?.into_iter().map(|member| vec![member]).collect()),
            Got::Hierarchy(at) => Ok(vec![vec![self.default_member(at)]]),
            Got::Dimension(_) => bail!("a dimension is not a set; name one of its hierarchies"),
            _ => bail!("expected a set"),
        }
    }

    fn member(&self, got: Got) -> Result<Member> {
        match got {
            Got::Member(member) => Ok(member),
            Got::Hierarchy(at) => Ok(self.default_member(at)),
            _ => bail!("expected a member"),
        }
    }

    fn eval(&self, expr: &Expr) -> Result<Got> {
        match expr {
            Expr::Name(segments) => self.resolve(segments),
            Expr::Set(items) => {
                let mut set = Vec::new();
                for item in items {
                    set.extend(self.set(self.eval(item)?)?);
                }
                Ok(Got::Set(set))
            }
            Expr::Tuple(items) => {
                let mut tuple = Vec::new();
                for item in items {
                    match self.eval(item)? {
                        Got::Member(member) => tuple.push(member),
                        Got::Tuple(members) => tuple.extend(members),
                        Got::Set(mut set) if set.len() == 1 => tuple.extend(set.pop().expect("one tuple")),
                        Got::Hierarchy(at) => tuple.push(self.default_member(at)),
                        _ => bail!("a tuple holds members"),
                    }
                }
                Ok(Got::Tuple(tuple))
            }
            Expr::Call(name, arguments) => self.call(name, arguments),
            Expr::Method(target, name, arguments) => self.method(target, name, arguments),
            Expr::Number(number) => Ok(Got::Number(*number)),
            Expr::Text(_) => bail!("a string is not supported here"),
            Expr::Word(_) => Ok(Got::Word),
            Expr::Empty => Ok(Got::Empty),
        }
    }

    fn method(&self, target: &Expr, name: &str, arguments: &[Expr]) -> Result<Got> {
        if !arguments.is_empty() {
            bail!(".{name} takes no arguments here");
        }
        let got = self.eval(target)?;
        let members = |at: usize, level: Option<u32>| -> Result<Got> {
            let mut set = Vec::new();
            match level {
                Some(level) => set.extend(self.level(at, level)?),
                None if at == MEASURES => set.extend(self.level(at, 0)?),
                None => {
                    set.extend(self.level(at, 0)?);
                    set.extend(self.level(at, 1)?);
                }
            }
            Ok(Got::Set(set.into_iter().map(|member| vec![member]).collect()))
        };
        match (name, got) {
            ("MEMBERS" | "ALLMEMBERS", Got::Hierarchy(at)) => members(at, None),
            ("MEMBERS" | "ALLMEMBERS", Got::Level(at, level)) => members(at, Some(level)),
            ("MEMBERS" | "ALLMEMBERS", Got::Dimension(dimension)) => {
                let at: usize = self.cube.dimensions[..dimension]
                    .iter()
                    .map(|dimension| dimension.hierarchies.len())
                    .sum();
                members(at, None)
            }
            ("CHILDREN", got) => {
                let member = self.member(got)?;
                Ok(Got::Set(
                    self.children(&member)?.into_iter().map(|member| vec![member]).collect(),
                ))
            }
            ("PARENT", got) => match self.member(got)? {
                Member::Key(at, _) | Member::Unknown(at) => Ok(Got::Member(Member::All(at))),
                _ => Ok(Got::Set(Vec::new())),
            },
            ("SIBLINGS", got) => match self.member(got)? {
                member @ Member::All(_) => Ok(Got::Set(vec![vec![member]])),
                member => members(member.hierarchy(), Some(1)),
            },
            ("FIRSTCHILD", got) => {
                let member = self.member(got)?;
                Ok(match self.children(&member)?.into_iter().next() {
                    Some(child) => Got::Member(child),
                    None => Got::Set(Vec::new()),
                })
            }
            ("LEVEL", got) => match self.member(got)? {
                Member::All(at) => Ok(Got::Level(at, 0)),
                Member::Measure(_) => Ok(Got::Level(MEASURES, 0)),
                member => Ok(Got::Level(member.hierarchy(), 1)),
            },
            ("HIERARCHY", got) => Ok(Got::Hierarchy(self.member(got)?.hierarchy())),
            ("DEFAULTMEMBER", Got::Hierarchy(at)) => Ok(Got::Member(self.default_member(at))),
            (name, _) => bail!(".{name} is not supported here"),
        }
    }

    /// The position in each tuple of `set` of the hierarchy of `level`, or 0.
    fn position(&self, set: &Set, level: Option<&Got>) -> usize {
        let at = match level {
            Some(Got::Level(at, _) | Got::Hierarchy(at)) => *at,
            _ => return 0,
        };
        set.first()
            .and_then(|tuple| tuple.iter().position(|member| member.hierarchy() == at))
            .unwrap_or(0)
    }

    fn call(&self, name: &str, arguments: &[Expr]) -> Result<Got> {
        let argument = |at: usize| -> Result<Got> {
            match arguments.get(at) {
                Some(expr) => self.eval(expr),
                None => Ok(Got::Empty),
            }
        };
        let set = |at: usize| -> Result<Set> {
            match arguments.get(at) {
                Some(expr) => self.set(self.eval(expr)?),
                None => bail!("{name} takes a set"),
            }
        };
        match name {
            "HIERARCHIZE" => {
                let mut set = set(0)?;
                set.sort_by_cached_key(|tuple| tuple.iter().map(|member| self.rank(member)).collect::<Vec<_>>());
                Ok(Got::Set(set))
            }
            "ADDCALCULATEDMEMBERS" | "STRIPCALCULATEDMEMBERS" | "VISUALTOTALS" => Ok(Got::Set(set(0)?)),
            "CROSSJOIN" | "NONEMPTYCROSSJOIN" => {
                let mut joined: Set = vec![Vec::new()];
                for at in 0..arguments.len() {
                    let right = set(at)?;
                    let mut next = Vec::with_capacity(joined.len() * right.len());
                    for left in &joined {
                        for tuple in &right {
                            let mut both = left.clone();
                            both.extend(tuple.iter().cloned());
                            next.push(both);
                        }
                    }
                    joined = next;
                }
                Ok(Got::Set(joined))
            }
            "DRILLDOWNLEVEL" => {
                let given = set(0)?;
                let level = argument(1)?;
                let at = match (&level, argument(2)?) {
                    (_, Got::Number(index)) => index as usize,
                    (Got::Empty, _) => 0,
                    (level, _) => self.position(&given, Some(level)),
                };
                let mut set = Vec::new();
                for (index, tuple) in given.iter().enumerate() {
                    set.push(tuple.clone());
                    let Some(member) = tuple.get(at) else { continue };
                    let next_is_child = given
                        .get(index + 1)
                        .and_then(|next| next.get(at))
                        .is_some_and(|next| matches!(member, Member::All(_)) && !matches!(next, Member::All(_)));
                    if next_is_child {
                        continue;
                    }
                    for child in self.children(member)? {
                        let mut drilled = tuple.clone();
                        drilled[at] = child;
                        set.push(drilled);
                    }
                }
                Ok(Got::Set(set))
            }
            "DRILLDOWNMEMBER" => {
                let (given, members) = (set(0)?, set(1)?);
                let wanted: HashSet<Member> = members.into_iter().flatten().collect();
                let mut set = Vec::new();
                for tuple in given {
                    set.push(tuple.clone());
                    for (at, member) in tuple.iter().enumerate() {
                        if wanted.contains(member) {
                            for child in self.children(member)? {
                                let mut drilled = tuple.clone();
                                drilled[at] = child;
                                set.push(drilled);
                            }
                            break;
                        }
                    }
                }
                Ok(Got::Set(set))
            }
            "DRILLUPLEVEL" => {
                let given = set(0)?;
                let at = self.position(&given, Some(&argument(1)?));
                Ok(Got::Set(
                    given
                        .into_iter()
                        .filter(|tuple| {
                            tuple
                                .get(at)
                                .is_none_or(|member| matches!(member, Member::All(_) | Member::Measure(_)))
                        })
                        .collect(),
                ))
            }
            "DRILLUPMEMBER" => {
                let (given, members) = (set(0)?, set(1)?);
                let wanted: HashSet<Member> = members.into_iter().flatten().collect();
                let drilled: HashSet<usize> = wanted
                    .iter()
                    .filter(|member| matches!(member, Member::All(_)))
                    .map(Member::hierarchy)
                    .collect();
                Ok(Got::Set(
                    given
                        .into_iter()
                        .filter(|tuple| {
                            !tuple.iter().any(|member| {
                                matches!(member, Member::Key(..) | Member::Unknown(_))
                                    && drilled.contains(&member.hierarchy())
                            })
                        })
                        .collect(),
                ))
            }
            "EXCEPT" => {
                let removed: HashSet<Tuple> = set(1)?.into_iter().collect();
                Ok(Got::Set(
                    set(0)?.into_iter().filter(|tuple| !removed.contains(tuple)).collect(),
                ))
            }
            "UNION" | "DISTINCT" => {
                let mut seen = HashSet::new();
                let mut kept = Vec::new();
                for at in 0..arguments.len() {
                    for tuple in set(at)? {
                        if seen.insert(tuple.clone()) {
                            kept.push(tuple);
                        }
                    }
                }
                Ok(Got::Set(kept))
            }
            "HEAD" | "TAIL" => {
                let given = set(0)?;
                let count = match argument(1)? {
                    Got::Number(count) => count as usize,
                    Got::Empty => 1,
                    _ => bail!("{name} takes a number of tuples"),
                };
                let count = count.min(given.len());
                Ok(Got::Set(match name {
                    "HEAD" => given[..count].to_vec(),
                    _ => given[given.len() - count..].to_vec(),
                }))
            }
            "MEMBERS" => bail!("Members() of a string is not supported"),
            name => bail!("the MDX function {name} is not supported yet"),
        }
    }
}

/// What a `SELECT` asks of its cells besides its axes: the filters of its subselects and
/// `WHERE`, and the measure the `WHERE` names.
struct Slicer {
    filters: Filters,
    measure: Option<usize>,
    /// The members the `WHERE` names alone in their hierarchy, for the slicer axis.
    members: Vec<Member>,
}

impl Context<'_> {
    /// Keeps `filters` to the members of `set` in each hierarchy it holds but `All`.
    fn restrict(filters: &mut Filters, set: &Set) {
        let mut by: BTreeMap<usize, (bool, HashSet<Option<String>>)> = BTreeMap::new();
        for member in set.iter().flatten() {
            let entry = by.entry(member.hierarchy()).or_default();
            match member {
                Member::All(_) => entry.0 = true,
                Member::Key(_, key) => {
                    entry.1.insert(Some(key.clone()));
                }
                Member::Unknown(_) => {
                    entry.1.insert(None);
                }
                Member::Measure(_) => {}
            }
        }
        for (at, (all, keys)) in by {
            if at == MEASURES || all {
                continue;
            }
            match filters.get_mut(&at) {
                Some(kept) => kept.retain(|key| keys.contains(key)),
                None => {
                    filters.insert(at, keys);
                }
            }
        }
    }

    /// The slicer of `select`, with those of the subselects it reads from.
    fn slicer(&self, select: &mdx::Select) -> Result<Slicer> {
        let mut slicer = match &select.from {
            mdx::From::Cube(_) => Slicer {
                filters: Filters::new(),
                measure: None,
                members: Vec::new(),
            },
            mdx::From::Select(inner) => {
                let mut slicer = self.slicer(inner)?;
                for axis in &inner.axes {
                    let set = self.set(self.eval(&axis.set)?)?;
                    Self::restrict(&mut slicer.filters, &set);
                }
                slicer.members.clear();
                slicer
            }
        };
        if let Some(expr) = &select.slicer {
            let items: Vec<&Expr> = match expr {
                Expr::Tuple(items) => items.iter().collect(),
                expr => vec![expr],
            };
            for item in items {
                let set = self.set(self.eval(item)?)?;
                let members: Vec<&Member> = set.iter().flatten().collect();
                for member in &members {
                    if let Member::Measure(at) = member {
                        slicer.measure = Some(*at);
                    }
                }
                if let [member] = members.as_slice() {
                    slicer.members.push((*member).clone());
                }
                Self::restrict(&mut slicer.filters, &set);
            }
        }
        Ok(slicer)
    }

    /// The value of each cell of `axes`, by ordinal, or none for an empty one.
    fn cells(&self, axes: &[Set], slicer: &Slicer) -> Result<Vec<Option<Value<'static>>>> {
        if self.cube.measures.is_empty() {
            bail!("the cube has no measures");
        }
        let total: usize = axes.iter().map(Vec::len).product();
        // The measure and coordinate of each cell, with none for a cell whose tuples
        // name two members of one hierarchy.
        let mut wanted: Vec<Option<Wanted>> = Vec::with_capacity(total);
        let mut patterns: BTreeMap<Vec<usize>, HashMap<Key, Vec<Accumulator>>> = BTreeMap::new();
        let mut used: Vec<usize> = Vec::new();
        for ordinal in 0..total {
            let mut rest = ordinal;
            let mut measure = None;
            let mut coordinate: BTreeMap<usize, Option<String>> = BTreeMap::new();
            let mut clash = false;
            for axis in axes {
                let tuple = &axis[rest % axis.len()];
                rest /= axis.len();
                for member in tuple {
                    let key = match member {
                        Member::Measure(at) => {
                            measure = Some(*at);
                            continue;
                        }
                        Member::All(_) => continue,
                        Member::Key(_, key) => Some(key.clone()),
                        Member::Unknown(_) => None,
                    };
                    if let Some(was) = coordinate.insert(member.hierarchy(), key.clone()) {
                        clash |= was != key;
                    }
                }
            }
            let measure = measure.or(slicer.measure).unwrap_or(0);
            if clash {
                wanted.push(None);
                continue;
            }
            if !used.contains(&measure) {
                used.push(measure);
            }
            patterns.entry(coordinate.keys().copied().collect()).or_default();
            wanted.push(Some((measure, coordinate.into_iter().collect())));
        }
        let mut hierarchies: Vec<usize> = patterns.keys().flatten().copied().collect();
        hierarchies.extend(slicer.filters.keys().copied());
        hierarchies.sort_unstable();
        hierarchies.dedup();
        let mut columns: Vec<String> = hierarchies
            .iter()
            .map(|at| self.hierarchy(*at).column.clone())
            .collect();
        let mut measure_columns = Vec::new();
        for at in &used {
            measure_columns.push(self.cube.measures[*at].column.as_ref().map(|column| {
                columns.iter().position(|known| known == column).unwrap_or_else(|| {
                    columns.push(column.clone());
                    columns.len() - 1
                })
            }));
        }
        let mut dimensions: Vec<String> = hierarchies
            .iter()
            .map(|at| self.hierarchy(*at).dimension.clone())
            .collect();
        dimensions.dedup();
        let filters: Vec<(usize, &HashSet<Option<String>>)> = slicer
            .filters
            .iter()
            .map(|(at, keys)| (hierarchies.iter().position(|known| known == at).expect("listed"), keys))
            .collect();
        let places: Vec<(Vec<usize>, Vec<usize>)> = patterns
            .keys()
            .map(|pattern| {
                let places = pattern
                    .iter()
                    .map(|at| hierarchies.iter().position(|known| known == at).expect("listed"))
                    .collect();
                (pattern.clone(), places)
            })
            .collect();
        let kinds: Vec<_> = used.iter().map(|at| self.cube.measures[*at].kind.clone()).collect();
        self.facts.scan(self.cube, &dimensions, &columns, &mut |values| {
            let keys: Vec<Option<String>> = (0..hierarchies.len()).map(|at| key_of(&values[at])).collect();
            if filters.iter().any(|(at, kept)| !kept.contains(&keys[*at])) {
                return Ok(());
            }
            for (pattern, places) in &places {
                let key: Vec<Option<String>> = places.iter().map(|at| keys[*at].clone()).collect();
                let groups = patterns.get_mut(pattern).expect("each pattern has its groups");
                let accumulators = groups
                    .entry(key)
                    .or_insert_with(|| kinds.iter().cloned().map(Accumulator::new).collect());
                for (accumulator, column) in accumulators.iter_mut().zip(&measure_columns) {
                    accumulator.step(column.map(|at| values[at].clone()))?;
                }
            }
            Ok(())
        })?;
        Ok(wanted
            .into_iter()
            .map(|cell| {
                let (measure, coordinate) = cell?;
                let pattern: Vec<usize> = coordinate.iter().map(|(at, _)| *at).collect();
                let key: Vec<Option<String>> = coordinate.into_iter().map(|(_, key)| key).collect();
                let accumulators = patterns.get(&pattern)?.get(&key)?;
                let at = used.iter().position(|known| *known == measure)?;
                Some(accumulators[at].value()).filter(|value| !matches!(value, Value::Null))
            })
            .collect())
    }
}

/// The ordinal of the cell at `indices`, one for each axis.
fn ordinal(indices: &[usize], sizes: &[usize]) -> usize {
    let mut ordinal = 0;
    for (index, size) in indices.iter().zip(sizes).rev() {
        ordinal = ordinal * size + index;
    }
    ordinal
}

/// Keeps the tuples of each axis that have a cell with a value, if the axis is `NON
/// EMPTY`, and otherwise those without an unknown member and those with a value, and
/// gives the cells of the axes that remain.
fn keep(
    axes: Vec<Set>,
    non_empty: &[bool],
    cells: Vec<Option<Value<'static>>>,
) -> (Vec<Set>, Vec<Option<Value<'static>>>) {
    let sizes: Vec<usize> = axes.iter().map(Vec::len).collect();
    let mut filled: Vec<Vec<bool>> = sizes.iter().map(|size| vec![false; *size]).collect();
    for (ordinal, cell) in cells.iter().enumerate() {
        if cell.is_none() {
            continue;
        }
        let mut rest = ordinal;
        for (axis, size) in sizes.iter().enumerate() {
            filled[axis][rest % size] = true;
            rest /= size;
        }
    }
    let kept: Vec<Vec<usize>> = axes
        .iter()
        .enumerate()
        .map(|(axis, set)| {
            (0..set.len())
                .filter(|index| {
                    let unknown = set[*index].iter().any(|member| matches!(member, Member::Unknown(_)));
                    filled[axis][*index] || !(non_empty[axis] || unknown)
                })
                .collect()
        })
        .collect();
    let new_sizes: Vec<usize> = kept.iter().map(Vec::len).collect();
    let total: usize = new_sizes.iter().product();
    let mut new_cells = Vec::with_capacity(total);
    for new_ordinal in 0..total {
        let mut rest = new_ordinal;
        let indices: Vec<usize> = new_sizes
            .iter()
            .enumerate()
            .map(|(axis, size)| {
                let index = kept[axis][rest % size];
                rest /= size;
                index
            })
            .collect();
        new_cells.push(cells[ordinal(&indices, &sizes)].clone());
    }
    let axes = axes
        .into_iter()
        .zip(&kept)
        .map(|(set, kept)| kept.iter().map(|index| set[*index].clone()).collect())
        .collect();
    (axes, new_cells)
}

/// The element of a cell property, as an MDDataSet names it, and its XSD type.
fn cell_property(name: &str) -> (String, Option<&'static str>) {
    let known = match name {
        "VALUE" => ("Value", None),
        "FORMATTED_VALUE" => ("FmtValue", Some("xsd:string")),
        "FORMAT_STRING" => ("FormatString", Some("xsd:string")),
        "LANGUAGE" => ("Language", Some("xsd:unsignedInt")),
        "BACK_COLOR" => ("BackColor", Some("xsd:unsignedInt")),
        "FORE_COLOR" => ("ForeColor", Some("xsd:unsignedInt")),
        "FONT_FLAGS" => ("FontFlags", Some("xsd:int")),
        "FONT_NAME" => ("FontName", Some("xsd:string")),
        "FONT_SIZE" => ("FontSize", Some("xsd:unsignedShort")),
        "ACTION_TYPE" => ("ActionType", Some("xsd:unsignedInt")),
        "UPDATEABLE" => ("Updateable", Some("xsd:unsignedInt")),
        name => return (name.to_string(), Some("xsd:string")),
    };
    (known.0.to_string(), known.1)
}

/// The XSD type and text of a cell's value.
fn typed(value: &Value<'_>) -> (&'static str, String) {
    match value {
        Value::Int(number) if i32::try_from(*number).is_ok() => ("xsd:int", number.to_string()),
        Value::Int(number) => ("xsd:long", number.to_string()),
        Value::Float(number) => ("xsd:double", number.to_string()),
        Value::Bool(value) => ("xsd:boolean", value.to_string()),
        Value::Scalar(crate::scalar::Scalar::Decimal(_)) => ("xsd:double", value.text().into_owned()),
        value => ("xsd:string", value.text().into_owned()),
    }
}

/// The properties of a member on an axis that an MDDataSet always gives: its element
/// and the property it is.
const MEMBER_PROPERTIES: [(&str, &str, &str); 5] = [
    ("UName", "MEMBER_UNIQUE_NAME", "xsd:string"),
    ("Caption", "MEMBER_CAPTION", "xsd:string"),
    ("LName", "LEVEL_UNIQUE_NAME", "xsd:string"),
    ("LNum", "LEVEL_NUMBER", "xsd:int"),
    ("DisplayInfo", "DISPLAY_INFO", "xsd:unsignedInt"),
];

/// The other member properties hawk gives, with their XSD types.
const OTHER_PROPERTIES: [(&str, &str); 6] = [
    ("PARENT_UNIQUE_NAME", "xsd:string"),
    ("HIERARCHY_UNIQUE_NAME", "xsd:string"),
    ("MEMBER_NAME", "xsd:string"),
    ("MEMBER_TYPE", "xsd:int"),
    ("CHILDREN_CARDINALITY", "xsd:unsignedInt"),
    ("PARENT_LEVEL", "xsd:unsignedInt"),
];

/// `DISPLAY_INFO`: the children a member has, up to 0xFFFF, with the bit that it is
/// drilled down, its children following it, and the bit that its parent is that of the
/// member before it.
const DRILLED_DOWN: u32 = 0x10000;
const SAME_PARENT_AS_PREVIOUS: u32 = 0x20000;

impl Context<'_> {
    fn hierarchy_name(&self, at: usize) -> String {
        match at {
            MEASURES => "[Measures]".to_string(),
            at => self.hierarchy(at).unique(),
        }
    }

    /// The value of the member property `name` of `member`, where `display` is its
    /// `DISPLAY_INFO`.
    fn member_property(&self, member: &Member, name: &str, display: u32) -> Result<Option<String>> {
        let at = member.hierarchy();
        let hierarchy = (at != MEASURES).then(|| self.hierarchy(at));
        Ok(match (name, member) {
            ("MEMBER_UNIQUE_NAME", Member::Measure(index)) => Some(self.cube.measures[*index].unique()),
            ("MEMBER_UNIQUE_NAME", Member::All(_)) => hierarchy.map(|hierarchy| hierarchy.all()),
            ("MEMBER_UNIQUE_NAME", Member::Key(_, key)) => hierarchy.map(|hierarchy| hierarchy.member(key)),
            ("MEMBER_UNIQUE_NAME", Member::Unknown(_)) => hierarchy.map(|hierarchy| hierarchy.unknown()),
            ("MEMBER_CAPTION" | "MEMBER_NAME", Member::Measure(index)) => Some(self.cube.measures[*index].name.clone()),
            ("MEMBER_CAPTION" | "MEMBER_NAME", Member::All(_)) => Some("All".to_string()),
            ("MEMBER_CAPTION" | "MEMBER_NAME", Member::Key(_, key)) => Some(key.clone()),
            ("MEMBER_CAPTION" | "MEMBER_NAME", Member::Unknown(_)) => Some("Unknown".to_string()),
            ("LEVEL_UNIQUE_NAME", Member::Measure(_)) => Some("[Measures].[MeasuresLevel]".to_string()),
            ("LEVEL_UNIQUE_NAME", Member::All(_)) => hierarchy.map(|hierarchy| hierarchy.all_level()),
            ("LEVEL_UNIQUE_NAME", _) => hierarchy.map(|hierarchy| hierarchy.level()),
            ("LEVEL_NUMBER", Member::Key(..) | Member::Unknown(_)) => Some("1".to_string()),
            ("LEVEL_NUMBER", _) => Some("0".to_string()),
            ("DISPLAY_INFO", _) => Some(display.to_string()),
            ("PARENT_UNIQUE_NAME", Member::Key(..) | Member::Unknown(_)) => hierarchy.map(|hierarchy| hierarchy.all()),
            ("PARENT_UNIQUE_NAME", _) => None,
            ("HIERARCHY_UNIQUE_NAME", member) => Some(self.hierarchy_name(member.hierarchy())),
            ("MEMBER_TYPE", Member::All(_)) => Some("2".to_string()),
            ("MEMBER_TYPE", Member::Measure(_)) => Some("3".to_string()),
            ("MEMBER_TYPE", _) => Some("1".to_string()),
            ("CHILDREN_CARDINALITY", member) => Some(self.children(member)?.len().to_string()),
            ("PARENT_LEVEL", _) => Some("0".to_string()),
            _ => None,
        })
    }

    /// The `DISPLAY_INFO` of the member at `at` in the tuple at `index` of `set`.
    fn display(&self, set: &Set, index: usize, at: usize) -> Result<u32> {
        let tuple = &set[index];
        let member = &tuple[at];
        let mut info = (self.children(member)?.len().min(0xFFFF)) as u32;
        let leading = |other: &Tuple| other.len() == tuple.len() && other[..at] == tuple[..at];
        if let Some(next) = set.get(index + 1).filter(|next| leading(next)) {
            if matches!(member, Member::All(_)) && matches!(next[at], Member::Key(..) | Member::Unknown(_)) {
                info |= DRILLED_DOWN;
            }
        }
        if let Some(previous) = index
            .checked_sub(1)
            .map(|previous| &set[previous])
            .filter(|previous| leading(previous))
        {
            let child = |member: &Member| matches!(member, Member::Key(..) | Member::Unknown(_));
            if child(member) && child(&previous[at]) {
                info |= SAME_PARENT_AS_PREVIOUS;
            }
        }
        Ok(info)
    }
}

/// Runs `statement` over the cubes, and gives the `root` of its MDDataSet.
pub fn execute(statement: &str, cubes: &[Cube], facts: &dyn Facts) -> Result<String> {
    let select = mdx::parse(statement)?;
    let mut from = &select.from;
    let name = loop {
        match from {
            mdx::From::Cube(name) => break name,
            mdx::From::Select(inner) => from = &inner.from,
        }
    };
    let cube = cubes
        .iter()
        .find(|cube| same(&cube.name, name))
        .ok_or_else(|| anyhow!("there is no cube called {name}"))?;
    let context = Context {
        cube,
        facts,
        keys: RefCell::new(HashMap::new()),
    };
    let mut axes: Vec<&mdx::Axis> = select.axes.iter().collect();
    axes.sort_by_key(|axis| axis.number);
    for (expected, axis) in axes.iter().enumerate() {
        if axis.number != expected {
            bail!("the axes are not numbered from 0 without a gap");
        }
    }
    let slicer = context.slicer(&select)?;
    let mut sets = Vec::new();
    for axis in &axes {
        let set = context.set(context.eval(&axis.set)?)?;
        if let Some(first) = set.first() {
            let hierarchies: Vec<usize> = first.iter().map(Member::hierarchy).collect();
            if set
                .iter()
                .any(|tuple| tuple.iter().map(Member::hierarchy).collect::<Vec<_>>() != hierarchies)
            {
                bail!("the tuples of an axis have to be of the same hierarchies, in the same order");
            }
        }
        sets.push(set);
    }
    let cells = context.cells(&sets, &slicer)?;
    let non_empty: Vec<bool> = axes.iter().map(|axis| axis.non_empty).collect();
    let (sets, cells) = keep(sets, &non_empty, cells);
    let cell_properties: Vec<String> = match select.cell_properties.is_empty() {
        true => vec![
            "VALUE".to_string(),
            "FORMATTED_VALUE".to_string(),
            "CELL_ORDINAL".to_string(),
        ],
        false => select.cell_properties.clone(),
    };
    let mut xml = String::new();
    xml.push_str(r#"<root xmlns="urn:schemas-microsoft-com:xml-analysis:mddataset" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">"#);
    xml.push_str("<OlapInfo><CubeInfo><Cube><CubeName>");
    xml.push_str(&escape(&cube.name));
    xml.push_str("</CubeName></Cube></CubeInfo><AxesInfo>");
    let on_axes: HashSet<usize> = sets
        .iter()
        .flat_map(|set| set.first().into_iter().flatten().map(Member::hierarchy))
        .chain(
            axes.iter()
                .zip(&sets)
                .filter(|(_, set)| set.is_empty())
                .flat_map(|_| None),
        )
        .collect();
    let mut slicer_hierarchies: Vec<usize> = vec![MEASURES];
    slicer_hierarchies.extend(0..cube.hierarchies().count());
    slicer_hierarchies.retain(|at| !on_axes.contains(at));
    let properties_of = |axis: Option<&mdx::Axis>| -> Vec<(String, &'static str)> {
        let asked = axis.map(|axis| axis.properties.as_slice()).unwrap_or_default();
        asked
            .iter()
            .filter(|name| !MEMBER_PROPERTIES.iter().any(|(_, property, _)| property == name))
            .filter_map(|name| {
                OTHER_PROPERTIES
                    .iter()
                    .find(|(known, _)| known == name)
                    .map(|(known, kind)| (known.to_string(), *kind))
            })
            .collect()
    };
    let hierarchy_info = |xml: &mut String, at: usize, others: &[(String, &'static str)]| {
        let name = escape(&context.hierarchy_name(at));
        xml.push_str(&format!(r#"<HierarchyInfo name="{name}">"#));
        for (element, property, kind) in MEMBER_PROPERTIES {
            xml.push_str(&format!(r#"<{element} name="{name}.[{property}]" type="{kind}"/>"#));
        }
        for (property, kind) in others {
            xml.push_str(&format!(r#"<{property} name="{name}.[{property}]" type="{kind}"/>"#));
        }
        xml.push_str("</HierarchyInfo>");
    };
    for (axis, set) in axes.iter().zip(&sets) {
        xml.push_str(&format!(r#"<AxisInfo name="Axis{}">"#, axis.number));
        let others = properties_of(Some(axis));
        for member in set.first().into_iter().flatten() {
            hierarchy_info(&mut xml, member.hierarchy(), &others);
        }
        xml.push_str("</AxisInfo>");
    }
    xml.push_str(r#"<AxisInfo name="SlicerAxis">"#);
    for at in &slicer_hierarchies {
        hierarchy_info(&mut xml, *at, &[]);
    }
    xml.push_str("</AxisInfo></AxesInfo><CellInfo>");
    for property in &cell_properties {
        if property == "CELL_ORDINAL" {
            continue;
        }
        let (element, kind) = cell_property(property);
        match kind {
            Some(kind) => xml.push_str(&format!(r#"<{element} name="{property}" type="{kind}"/>"#)),
            None => xml.push_str(&format!(r#"<{element} name="{property}"/>"#)),
        }
    }
    xml.push_str("</CellInfo></OlapInfo><Axes>");
    let member_xml =
        |xml: &mut String, member: &Member, display: u32, others: &[(String, &'static str)]| -> Result<()> {
            xml.push_str(&format!(
                r#"<Member Hierarchy="{}">"#,
                escape(&context.hierarchy_name(member.hierarchy()))
            ));
            for (element, property, _) in MEMBER_PROPERTIES {
                if let Some(value) = context.member_property(member, property, display)? {
                    xml.push_str(&format!("<{element}>{}</{element}>", escape(&value)));
                }
            }
            for (property, _) in others {
                if let Some(value) = context.member_property(member, property, display)? {
                    xml.push_str(&format!("<{property}>{}</{property}>", escape(&value)));
                }
            }
            xml.push_str("</Member>");
            Ok(())
        };
    for (axis, set) in axes.iter().zip(&sets) {
        let others = properties_of(Some(axis));
        xml.push_str(&format!(r#"<Axis name="Axis{}"><Tuples>"#, axis.number));
        for index in 0..set.len() {
            xml.push_str("<Tuple>");
            for (at, member) in set[index].iter().enumerate() {
                let display = context.display(set, index, at)?;
                member_xml(&mut xml, member, display, &others)?;
            }
            xml.push_str("</Tuple>");
        }
        xml.push_str("</Tuples></Axis>");
    }
    xml.push_str(r#"<Axis name="SlicerAxis"><Tuples><Tuple>"#);
    for at in &slicer_hierarchies {
        let member = slicer
            .members
            .iter()
            .find(|member| member.hierarchy() == *at)
            .cloned()
            .unwrap_or_else(|| match (*at, slicer.measure) {
                (MEASURES, Some(measure)) => Member::Measure(measure),
                (at, _) => context.default_member(at),
            });
        member_xml(&mut xml, &member, 0, &[])?;
    }
    xml.push_str("</Tuple></Tuples></Axis></Axes><CellData>");
    for (ordinal, cell) in cells.iter().enumerate() {
        let Some(value) = cell else { continue };
        let (kind, text) = typed(value);
        xml.push_str(&format!(r#"<Cell CellOrdinal="{ordinal}">"#));
        for property in &cell_properties {
            match property.as_str() {
                "VALUE" => xml.push_str(&format!(r#"<Value xsi:type="{kind}">{}</Value>"#, escape(&text))),
                "FORMATTED_VALUE" => xml.push_str(&format!("<FmtValue>{}</FmtValue>", escape(&text))),
                "FORMAT_STRING" => xml.push_str("<FormatString>Standard</FormatString>"),
                "LANGUAGE" => xml.push_str("<Language>1033</Language>"),
                _ => {}
            }
        }
        xml.push_str("</Cell>");
    }
    xml.push_str("</CellData></root>");
    Ok(xml)
}

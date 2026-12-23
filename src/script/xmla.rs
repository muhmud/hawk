//! `server:xmla(path, { star, ... }, options)`: serves stars over XMLA; see `crate::xmla`.
//! Each star is a cube. The key and each column of a dimension are its hierarchies, e.g.
//! `[customer].[id]` and `[customer].[city]`, and the star's measures are the cube's.
//!
//! Glossary:
//!   part  a dimension of a star's plan, as `star.rs` makes it: `name`, `key`, `columns`,
//!         `target`, the dimension's table, and `calendar`

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{anyhow, Result};
use mlua::{AnyUserData, Lua, ObjectLike, Table};

use super::stream::Stream;
use crate::group::Kind;
use crate::value::Value;
use crate::xmla::model::{key_of, Cube, Dimension, Facts, Hierarchy, Measure};

/// The catalog a server has when its options name none.
const CATALOG: &str = "hawk";

/// What `server:xmla()` serves.
pub(super) struct Served {
    pub catalog: String,
    pub cubes: Vec<Cube>,
    stars: Vec<Star>,
}

struct Star {
    table: Table,
    /// For each hierarchy of the star's cube, in the order of `Cube::hierarchies()`, its
    /// dimension's table and the column of it that holds its members.
    members: Vec<(AnyUserData, String)>,
}

fn kind(name: &str) -> Option<Kind> {
    Some(match name {
        "count" => Kind::Count,
        "sum" => Kind::Sum,
        "avg" => Kind::Avg,
        "min" => Kind::Min,
        "max" => Kind::Max,
        "first" => Kind::First,
        "last" => Kind::Last,
        "count_distinct" => Kind::CountDistinct,
        "stddev" => Kind::Stddev,
        "variance" => Kind::Variance,
        "all" => Kind::All,
        "any" => Kind::Any,
        _ => return None,
    })
}

/// The cube of the star `table`, a value that `star()` gave, and how to read it.
fn cube(table: Table) -> mlua::Result<(Cube, Star)> {
    let failed = |message: String| mlua::Error::runtime(format!("xmla: {message}"));
    let plan: Table = table
        .get::<Option<Table>>("plan")?
        .ok_or_else(|| failed("serves stars, e.g. api:xmla(\"/xmla\", { sales })".to_string()))?;
    let name: String = plan.get("name")?;
    let mut dimensions = Vec::new();
    let mut members = Vec::new();
    for part in plan.get::<Table>("dimensions")?.sequence_values::<Table>() {
        let part = part?;
        let dimension: String = part.get("name")?;
        let key: String = part.get("key")?;
        let target: AnyUserData = part.get("target")?;
        let mut hierarchies = vec![Hierarchy {
            dimension: dimension.clone(),
            name: key.clone(),
            column: dimension.clone(),
        }];
        members.push((target.clone(), key));
        for column in part.get::<Table>("columns")?.sequence_values::<String>() {
            let column = column?;
            hierarchies.push(Hierarchy {
                dimension: dimension.clone(),
                name: column.clone(),
                column: format!("{dimension}_{column}"),
            });
            members.push((target.clone(), column));
        }
        dimensions.push(Dimension {
            name: dimension,
            time: part.get::<Option<bool>>("calendar")?.unwrap_or(false),
            hierarchies,
        });
    }
    let select: Table = plan.get::<Table>("fact")?.get("select")?;
    let mut measures = Vec::new();
    for pair in plan.get::<Table>("measures")?.pairs::<String, String>() {
        let (measure, aggregate) = pair?;
        let kind = kind(&aggregate).ok_or_else(|| {
            failed(format!(
                "{name}: the measure {measure}, a {aggregate}(), cannot be served over XMLA"
            ))
        })?;
        let column = select.contains_key(measure.as_str())?.then(|| measure.clone());
        measures.push(Measure {
            name: measure,
            kind,
            column,
        });
    }
    let cube = Cube {
        name,
        dimensions,
        measures,
    };
    Ok((cube, Star { table, members }))
}

/// What `server:xmla()` serves of `stars`, a list of what `star()` gave.
pub(super) fn served(stars: Table, options: Option<Table>) -> mlua::Result<Served> {
    let mut catalog = CATALOG.to_string();
    for pair in options
        .iter()
        .flat_map(|options| options.pairs::<String, mlua::Value>())
    {
        match pair? {
            (option, mlua::Value::String(text)) if option == "catalog" => catalog = text.to_str()?.to_string(),
            (option, _) if option == "catalog" => {
                return Err(mlua::Error::runtime(
                    "xmla: catalog is a name, e.g. { catalog = \"shop\" }",
                ))
            }
            (option, _) => {
                return Err(mlua::Error::runtime(format!(
                    "xmla: no option is called \"{option}\"; there is catalog"
                )))
            }
        }
    }
    let mut served = Served {
        catalog,
        cubes: Vec::new(),
        stars: Vec::new(),
    };
    for star in stars.sequence_values::<Table>() {
        let (cube, star) = cube(star?)?;
        if served
            .cubes
            .iter()
            .any(|known| known.name.eq_ignore_ascii_case(&cube.name))
        {
            return Err(mlua::Error::runtime(format!(
                "xmla: two stars are called {}",
                cube.name
            )));
        }
        served.cubes.push(cube);
        served.stars.push(star);
    }
    if served.cubes.is_empty() {
        return Err(mlua::Error::runtime(
            "xmla: serves stars, e.g. api:xmla(\"/xmla\", { sales })",
        ));
    }
    Ok(served)
}

/// Reads the facts of what a server serves, in the program's Lua.
pub(super) struct Reading<'a> {
    pub lua: &'a Lua,
    pub served: &'a Served,
}

impl Reading<'_> {
    fn star(&self, cube: &Cube) -> Result<&Star> {
        let at = self
            .served
            .cubes
            .iter()
            .position(|known| known.name == cube.name)
            .ok_or_else(|| anyhow!("there is no cube called {}", cube.name))?;
        Ok(&self.served.stars[at])
    }

    /// The rows of `stream`, the values of `columns` of each.
    fn read(stream: AnyUserData, columns: &[String]) -> Result<Vec<Vec<Value<'static>>>> {
        let stream = stream.borrow::<Stream>().map_err(|error| anyhow!("{error}"))?.clone();
        let held: Rc<RefCell<Vec<Vec<Value<'static>>>>> = Rc::default();
        let columns = columns.to_vec();
        let into = held.clone();
        stream.each(Rc::new(RefCell::new(move |row: crate::record::Row<'_>| {
            into.borrow_mut()
                .push(columns.iter().map(|column| row.named(column).owned()).collect());
            Ok(())
        })))?;
        Ok(Rc::try_unwrap(held).map(RefCell::into_inner).unwrap_or_default())
    }
}

impl Facts for Reading<'_> {
    fn scan(
        &self,
        cube: &Cube,
        dimensions: &[String],
        columns: &[String],
        each: &mut dyn FnMut(&[Value<'_>]) -> Result<()>,
    ) -> Result<()> {
        let star = self.star(cube)?;
        let wanted = self.lua.create_sequence_from(dimensions.iter().map(String::as_str))?;
        let rows: AnyUserData = star.table.call_method("rows", wanted)?;
        for values in Self::read(rows, columns)? {
            each(&values)?;
        }
        Ok(())
    }

    fn members(&self, cube: &Cube, hierarchy: &Hierarchy) -> Result<Vec<String>> {
        let star = self.star(cube)?;
        let at = cube
            .hierarchies()
            .position(|known| std::ptr::eq(known, hierarchy))
            .ok_or_else(|| anyhow!("the cube {} has no hierarchy {}", cube.name, hierarchy.unique()))?;
        let (target, column) = &star.members[at];
        let named = self.lua.create_sequence_from([column.as_str()])?;
        let rows: AnyUserData = target.call_method("rows", ())?;
        let rows: AnyUserData = rows.call_method("distinct", named.clone())?;
        let rows: AnyUserData = rows.call_method("sort", named)?;
        let values = Self::read(rows, std::slice::from_ref(column))?;
        Ok(values.iter().filter_map(|row| key_of(&row[0])).collect())
    }
}

//! The cubes that XMLA serves, and how MDX names their parts.
//!
//! Glossary:
//!   cube       a star, by its name, e.g. `sales`
//!   hierarchy  a column of a dimension, as an attribute hierarchy of two levels: the
//!              level `(All)`, whose one member is `All`, and the level of the column's
//!              values, named as the hierarchy, e.g. `[customer].[city].[city]`
//!   member     `All`, a value of the column by its key, e.g. `[customer].[city].&[leeds]`,
//!              or `Unknown`, under which are the facts whose dimension lacks their row
//!   key        the text of a value, as `Value::text()` gives it, by which a member is
//!              named and facts are grouped
//!   measures   the dimension `[Measures]`, whose members are the cube's measures

use anyhow::Result;

use crate::group::Kind;
use crate::value::Value;

pub struct Cube {
    pub name: String,
    pub dimensions: Vec<Dimension>,
    pub measures: Vec<Measure>,
}

pub struct Dimension {
    pub name: String,
    /// Whether it is a calendar, which XMLA calls a time dimension.
    pub time: bool,
    pub hierarchies: Vec<Hierarchy>,
}

pub struct Hierarchy {
    pub dimension: String,
    pub name: String,
    /// The column of the facts that holds its values.
    pub column: String,
}

pub struct Measure {
    pub name: String,
    pub kind: Kind,
    /// The column of the facts it aggregates, or none for a count of facts.
    pub column: Option<String>,
}

/// What XMLA reads of the cubes.
pub trait Facts {
    /// Gives `each` the values of `columns` of each fact of `cube`, in their order.
    /// `dimensions` names the dimensions whose columns are among them.
    fn scan(
        &self,
        cube: &Cube,
        dimensions: &[String],
        columns: &[String],
        each: &mut dyn FnMut(&[Value<'_>]) -> Result<()>,
    ) -> Result<()>;

    /// The keys of the members of `hierarchy`, sorted, from its dimension's table.
    fn members(&self, cube: &Cube, hierarchy: &Hierarchy) -> Result<Vec<String>>;
}

/// `name` in brackets, as MDX quotes it.
pub fn bracket(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

impl Hierarchy {
    pub fn unique(&self) -> String {
        format!("{}.{}", bracket(&self.dimension), bracket(&self.name))
    }

    pub fn all_level(&self) -> String {
        format!("{}.[(All)]", self.unique())
    }

    pub fn level(&self) -> String {
        format!("{}.{}", self.unique(), bracket(&self.name))
    }

    pub fn all(&self) -> String {
        format!("{}.[All]", self.unique())
    }

    pub fn unknown(&self) -> String {
        format!("{}.[Unknown]", self.unique())
    }

    pub fn member(&self, key: &str) -> String {
        format!("{}.&{}", self.unique(), bracket(key))
    }
}

impl Dimension {
    pub fn unique(&self) -> String {
        bracket(&self.name)
    }
}

impl Measure {
    pub fn unique(&self) -> String {
        format!("[Measures].{}", bracket(&self.name))
    }
}

impl Cube {
    /// Every hierarchy, in the order of the dimensions.
    pub fn hierarchies(&self) -> impl Iterator<Item = &Hierarchy> {
        self.dimensions.iter().flat_map(|dimension| &dimension.hierarchies)
    }
}

/// The key of `value`, or none for a null, whose member is `Unknown`.
pub fn key_of(value: &Value<'_>) -> Option<String> {
    match value {
        Value::Null => None,
        value => Some(value.text().into_owned()),
    }
}

//! Columns chosen by their names, as `matching "^q"` chooses them, and the expansion of a
//! table of columns that holds such a pattern into plain columns.
//!
//! Glossary:
//!   pattern   `matching "^q"`, which stands for every input column whose name it matches
//!   template  what `:as()` gives, the output name of each chosen column, e.g. `{}_total`
//!   named     a column a table names as it is, by name or position, e.g. `"id"` or `2`;
//!             no pattern chooses it

use std::collections::HashSet;
use std::rc::Rc;

use anyhow::{bail, Result};
use regex::Regex;

use crate::record::Layout;
use crate::stage::Expr;

/// How a pattern tests the name of a column.
pub enum Test {
    Regex(Regex),
    /// A function of the name, from the program.
    Function(NameTest),
}

/// Whether a function of the program passes the name of a column.
pub type NameTest = Box<dyn Fn(&str) -> Result<bool>>;

/// The columns that `matching()` chooses, and the names they take.
pub struct Matcher {
    pub test: Rc<Test>,
    /// The output name of each chosen column, where `{}` is its name and `{1}` the first
    /// group of the regex, e.g. `quarter_{1}`. Without one, a column keeps its name.
    pub template: Option<String>,
}

impl Matcher {
    /// This pattern, with `template` naming the columns it chooses.
    pub fn with_template(&self, template: String) -> Matcher {
        Matcher {
            test: self.test.clone(),
            template: Some(template),
        }
    }

    /// The name the column called `name` takes, or `None` if it is not chosen.
    pub fn renamed(&self, name: &str) -> Result<Option<String>> {
        let groups = match &*self.test {
            Test::Regex(regex) => match regex.captures(name) {
                Some(groups) => Some(groups),
                None => return Ok(None),
            },
            Test::Function(test) => match test(name)? {
                true => None,
                false => return Ok(None),
            },
        };
        let Some(template) = &self.template else {
            return Ok(Some(name.to_string()));
        };
        let mut renamed = String::new();
        let mut rest = template.as_str();
        while let Some(open) = rest.find('{') {
            renamed.push_str(&rest[..open]);
            let inside = &rest[open + 1..];
            let close = inside
                .find('}')
                .filter(|close| inside[..*close].bytes().all(|byte| byte.is_ascii_digit()));
            let Some(close) = close else {
                renamed.push('{');
                rest = inside;
                continue;
            };
            match &inside[..close] {
                "" => renamed.push_str(name),
                group => {
                    let number: usize = group.parse()?;
                    let found = groups.as_ref().and_then(|groups| groups.get(number));
                    let Some(found) = found else {
                        bail!("as: the template \"{template}\" has {{{group}}}, which the pattern has no group for");
                    };
                    renamed.push_str(found.as_str());
                }
            }
            rest = &inside[close + 1..];
        }
        renamed.push_str(rest);
        Ok(Some(renamed))
    }
}

/// A column of a table that may be a pattern, which `expand()` replaces with a column
/// for each input column the pattern chooses.
pub trait Expanding: Sized {
    /// The pattern this column reads, and whether an aggregate takes it in.
    fn pattern(&self) -> Option<(&Matcher, bool)>;

    /// What this column reads, if it reads the input as it is and is no aggregate.
    fn plain(&self) -> Option<&Expr>;

    /// This column, reading the input column at `position` and called `name`.
    fn chosen(&self, position: usize, name: String) -> Self;
}

/// `columns`, with each pattern replaced by a column for each input column of `layout`
/// it chooses, in input order. A pattern that chooses none gives no columns.
///
/// A pattern passes over the named columns of the table and those an earlier pattern
/// chose. A pattern an aggregate takes in passes over every column that is not
/// aggregated, wherever it is written, so that `{ "region", sum(matching "") }` does not
/// sum `region`. Two aggregates may take in the same columns, as
/// `sum(matching "^q"):as("{}_sum")` and `avg(matching "^q"):as("{}_avg")` do.
///
/// NOTE: the columns must be known before the first row; see `Layout::columns()`. A
/// stream whose records name their own fields is matched row by row where it is
/// matched at all, as in `Select`.
pub fn expand<C: Expanding>(columns: Vec<C>, layout: &Layout, step: &str) -> Result<Vec<C>> {
    if !columns.iter().any(|column| column.pattern().is_some()) {
        return Ok(columns);
    }
    if layout.names_in_records() {
        bail!("{step}: matching() needs the columns before the first row, as CSV with a header and Parquet have; for rows that name their own fields it works in select, drop and unpivot");
    }
    let names: &[Option<String>] = layout.columns().unwrap_or_default();
    let mut taken: HashSet<usize> = columns
        .iter()
        .filter_map(|column| named(column.plain()?, layout))
        .collect();
    // The columns each pattern that is not aggregated chooses, by its place in `columns`.
    let mut chosen: Vec<Vec<(usize, String)>> = Vec::with_capacity(columns.len());
    for column in &columns {
        let mut found = Vec::new();
        if let Some((matcher, false)) = column.pattern() {
            for (position, name) in names.iter().enumerate() {
                let Some(name) = name else {
                    continue;
                };
                if taken.contains(&position) {
                    continue;
                }
                if let Some(renamed) = matcher.renamed(name)? {
                    taken.insert(position);
                    found.push((position, renamed));
                }
            }
        }
        chosen.push(found);
    }
    let mut expanded = Vec::with_capacity(columns.len());
    for (column, found) in columns.into_iter().zip(chosen) {
        match column.pattern() {
            None => expanded.push(column),
            Some((_, false)) => {
                expanded.extend(found.into_iter().map(|(position, name)| column.chosen(position, name)))
            }
            Some((matcher, true)) => {
                for (position, name) in names.iter().enumerate() {
                    let Some(name) = name else {
                        continue;
                    };
                    if taken.contains(&position) {
                        continue;
                    }
                    if let Some(renamed) = matcher.renamed(name)? {
                        expanded.push(column.chosen(position, renamed));
                    }
                }
            }
        }
    }
    Ok(expanded)
}

/// The position of the input column that `expr` names, if it names one of `layout`.
fn named(expr: &Expr, layout: &Layout) -> Option<usize> {
    match expr {
        Expr::Name(name) => layout.position(name),
        Expr::Position(position) => Some(*position),
        Expr::FromEnd(back) => layout.columns()?.len().checked_sub(*back),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn regex(pattern: &str, template: Option<&str>) -> Matcher {
        Matcher {
            test: Rc::new(Test::Regex(Regex::new(pattern).unwrap())),
            template: template.map(str::to_string),
        }
    }

    /// A template names a chosen column by its name and the groups of the regex, and
    /// keeps a brace that is not a group as it is.
    #[test]
    fn templates_name_chosen_columns() {
        let matcher = regex("^q(\\d)_(\\w+)$", Some("{2}_quarter_{1} ({}) {x}"));
        assert_eq!(
            matcher.renamed("q3_sales").unwrap().as_deref(),
            Some("sales_quarter_3 (q3_sales) {x}")
        );
        assert_eq!(matcher.renamed("total").unwrap(), None);
        assert_eq!(regex("^q", None).renamed("qty").unwrap().as_deref(), Some("qty"));
        assert!(regex("^q", Some("{1}")).renamed("qty").is_err());
    }
}

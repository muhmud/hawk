//! The partitions of a table.
//!
//! Glossary:
//!   partition  a share of a table's rows, in trees of its own. The bytes that a row's key
//!              holds for the field the table is divided by say which, so every table of a
//!              store that is divided by a value of the same kind puts it in the same one.
//!              A table that is not divided has one
//!   count      how many partitions a table has, which is the same for every divided table
//!              of a store. The table's shape holds it
//!   layout     the names that the trees of a table have in the manifest. Those of a divided
//!              table hold its field and count, so rows that were stored by another division
//!              are known by them

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{bail, Result};

use super::disk::Handle;
use super::{codec, entry_key, shape, Core, Indexed, Kept, Page, Pages, Slot, Table, Tree, PAGE_BYTES};
use crate::schema::{Partition, Schema};

/// The count of a store whose first divided table this is.
const COUNT: usize = 16;

/// The reader whose position is the count that `Store::repartition()` set, if it was.
const PARTITIONS: &str = ":partitions";

pub(super) struct Part {
    /// The rows, by key.
    pub rows: Tree,
    /// The entries of each index, in the schema's order.
    pub indexes: Vec<Tree>,
}

/// The pages of the trees of a partition: its rows, then each index.
pub(super) type Held = Vec<Pages>;

impl Part {
    pub fn trees(&self) -> impl Iterator<Item = &Tree> {
        std::iter::once(&self.rows).chain(&self.indexes)
    }

    pub fn held(&self) -> Held {
        self.trees().map(|tree| tree.pages.borrow().clone()).collect()
    }

    /// Whether its trees have the pages `held`.
    pub fn is(&self, held: &Held) -> bool {
        self.trees()
            .zip(held)
            .all(|(tree, pages)| tree.pages.borrow().same(pages))
    }

    pub fn give(&self, held: &Held) {
        for (tree, pages) in self.trees().zip(held) {
            let same = tree.pages.borrow().same(pages);
            if !same {
                tree.pages.set(pages.clone());
            }
        }
    }
}

/// The partitions of a table of `schema` called `name`, with no rows, and the place in the key
/// of the field that divides it.
pub(super) fn parts(name: &str, schema: &Schema) -> (Vec<Part>, usize) {
    let part = || Part {
        rows: Tree::new(name.to_string()),
        indexes: schema
            .indexes
            .iter()
            .map(|index| Tree::new(format!("{name}: the index on {}", index.name())))
            .collect(),
    };
    let Some(Partition { field, count }) = &schema.partition else {
        return (vec![part()], 0);
    };
    let place = schema.key.iter().position(|name| name == field);
    let parts = (0..*count).map(|_| part()).collect();
    (parts, place.expect("a table is divided by a field of its key"))
}

/// What follows the name of a tree of partition `at` in the manifest, if its table is divided.
fn suffix(schema: &Schema, at: usize) -> String {
    match &schema.partition {
        None => String::new(),
        Some(Partition { field, count }) => format!("\0p{field}\x1f{count}\x1f{at}"),
    }
}

/// Whether the tree that the manifest calls `stored` is one of the rows of the table `name`.
pub(super) fn is_rows(name: &str, stored: &str) -> bool {
    let rest = stored.strip_prefix(name);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with("\0p"))
}

/// Fails unless `schema`, of the table `name`, may be divided as it says.
fn check(name: &str, schema: &Schema, field: &str) -> Result<()> {
    if !schema.key.iter().any(|key| key == field) {
        bail!(
            "{name}: partition = \"{field}\" needs {field} in the key, which is {}",
            schema.key.join(", ")
        );
    }
    let lacks = |index: &&crate::schema::Index| index.unique && !index.fields.iter().any(|name| name == field);
    if let Some(index) = schema.indexes.iter().find(lacks) {
        bail!(
            "{name}: the unique index on {} needs {field}, as a partition knows its own rows alone. Keep values that are unique across partitions in a table without one",
            index.name()
        );
    }
    Ok(())
}

impl Core {
    /// `schema`, of the table `name`, with the count of its partitions if it has any.
    /// `stored` is the shape that the store has of the table.
    pub(super) fn divided(
        &self,
        name: &str,
        schema: Arc<Schema>,
        stored: Option<&serde_json::Value>,
    ) -> Result<Arc<Schema>> {
        let Some(Partition { field, count: 0 }) = &schema.partition else {
            return Ok(schema);
        };
        check(name, &schema, field)?;
        let count = |shape: &serde_json::Value| shape::partition(shape).map(|partition| partition.count);
        let set = self.readers.borrow().get(PARTITIONS).map(|count| *count as usize);
        let count = match set.or_else(|| stored.and_then(count)) {
            Some(count) => count,
            None => {
                let catalog = self.catalog.borrow();
                let shapes = catalog
                    .values()
                    .filter_map(|known| serde_json::from_str(&known.shape).ok());
                let found = shapes.into_iter().find_map(|shape| count(&shape));
                found.unwrap_or(COUNT)
            }
        };
        let field = field.clone();
        Ok(Arc::new(Schema {
            partition: Some(Partition { field, count }),
            ..(*schema).clone()
        }))
    }
}

impl super::Store {
    /// Has the divided tables of the store declared from now on, in this run and later ones, have
    /// `count` partitions. Each moves its rows as it is declared. Fails once a divided table is
    /// declared, as the Luas that have it would have to declare it again.
    pub fn repartition(&self, count: usize) -> Result<()> {
        let _turn = self.turn()?;
        if !(1..=4096).contains(&count) {
            bail!("repartition: a store has from 1 to 4096 partitions");
        }
        let tables = self.tables.borrow();
        if let Some(table) = tables.values().find(|table| table.schema.partition.is_some()) {
            bail!(
                "repartition: {} has partitions already; call repartition() before the tables are declared",
                table.name
            );
        }
        drop(tables);
        self.seek(PARTITIONS, count as u64);
        self.save()
    }
}

impl Table {
    /// The partition that holds the row with `key`.
    pub(super) fn part_of(&self, key: &[u8]) -> Result<usize> {
        if self.parts.len() == 1 {
            return Ok(0);
        }
        let mut start = 0;
        for _ in 0..self.divider {
            start += codec::indexed_length(&key[start..])?;
        }
        let length = codec::indexed_length(&key[start..])?;
        Ok(self.part_for(&key[start..start + length]))
    }

    /// The partition of the rows whose keys hold `bytes` for the field that divides them.
    pub(super) fn part_for(&self, bytes: &[u8]) -> usize {
        crc32fast::hash(bytes) as usize % self.parts.len()
    }

    pub(super) fn part(&self, key: &[u8]) -> Result<&Part> {
        Ok(&self.parts[self.part_of(key)?])
    }

    /// The partitions that a read takes: the one at `only`, or all.
    pub(super) fn taken(&self, only: Option<usize>) -> &[Part] {
        match only {
            Some(at) => &self.parts[at..=at],
            None => &self.parts,
        }
    }

    /// The trees of the table.
    pub(super) fn trees(&self) -> impl Iterator<Item = &Tree> {
        self.parts.iter().flat_map(Part::trees)
    }

    /// Each tree of the table, with its name and fields in the manifest.
    pub(super) fn manifested(&self) -> Vec<(String, Vec<String>, &Tree)> {
        let mut trees = Vec::with_capacity(self.parts.len() * (1 + self.indexes.len()));
        for (at, part) in self.parts.iter().enumerate() {
            let suffix = suffix(&self.schema, at);
            trees.push((format!("{}{suffix}", self.name), self.fields(), &part.rows));
            for (indexed, tree) in self.indexes.iter().zip(&part.indexes) {
                trees.push((self.stored_index(indexed, at), Vec::new(), tree));
            }
        }
        trees
    }

    /// Takes the rows of the trees `stored`, whose pages are in `data`. Gives false, having taken
    /// none, if they are divided otherwise than the table is.
    pub(super) fn load_rows(&self, stored: &BTreeMap<String, Kept>, data: &Arc<dyn Handle>) -> bool {
        let names: Vec<String> = (0..self.parts.len())
            .map(|at| format!("{}{}", self.name, suffix(&self.schema, at)))
            .collect();
        let mut rows = stored.keys().filter(|tree| is_rows(&self.name, tree));
        if !rows.all(|tree| names.contains(tree)) {
            return false;
        }
        for (part, name) in self.parts.iter().zip(&names) {
            if let Some(kept) = stored.get(name) {
                part.rows.load(&kept.pages, data);
            }
        }
        true
    }

    /// Takes the entries of the index at `at` from the trees `stored`, if they have it whole.
    pub(super) fn load_index(&self, at: usize, stored: &BTreeMap<String, Kept>, data: &Arc<dyn Handle>) {
        let indexed = &self.indexes[at];
        let trees = (0..self.parts.len()).map(|part| stored.get(&self.stored_index(indexed, part)));
        let Some(trees) = trees.collect::<Option<Vec<_>>>() else {
            return;
        };
        for (part, kept) in self.parts.iter().zip(trees) {
            part.indexes[at].load(&kept.pages, data);
        }
        indexed.built.set(true);
    }

    /// The name that the manifest has for the tree of `indexed` in partition `at`.
    pub(super) fn stored_index(&self, indexed: &Indexed, at: usize) -> String {
        indexed.stored_name(&self.name) + &suffix(&self.schema, at)
    }

    /// Calls `each` with every entry of `parts` from the key `from` on, in key order, as the
    /// table is when the call begins, until it gives false.
    pub(super) fn entries_from(
        &self,
        parts: &[Part],
        from: &[u8],
        mut each: impl FnMut(&[u8]) -> Result<bool>,
    ) -> Result<()> {
        let held: Vec<Pages> = parts.iter().map(|part| part.rows.pages.borrow().clone()).collect();
        let mut cursors = Vec::with_capacity(parts.len());
        for (part, pages) in parts.iter().zip(&held) {
            let mut slots = pages.from(from);
            let mut cursor = Cursor {
                tree: &part.rows,
                page: None,
                at: 0,
                key: 0..0,
            };
            cursor.turn(&mut slots)?;
            if let Some(page) = &cursor.page {
                cursor.at = page.find(from).unwrap_or_else(|at| at);
                if cursor.at == page.len() {
                    cursor.turn(&mut slots)?;
                }
            }
            if cursor.page.is_some() {
                cursors.push((cursor, slots));
            }
        }
        cursors.iter_mut().for_each(|(cursor, _)| cursor.find_key());
        // The places in `cursors` of those that have rows left, that with the least key last.
        let mut order: Vec<usize> = (0..cursors.len()).collect();
        order.sort_by(|a, b| cursors[*b].0.key().cmp(cursors[*a].0.key()));
        while let Some(at) = order.pop() {
            loop {
                let (cursor, slots) = &mut cursors[at];
                let page = cursor.page.as_ref().expect("a cursor here has a page");
                if !each(page.entry(cursor.at))? {
                    return Ok(());
                }
                cursor.at += 1;
                if cursor.at == page.len() {
                    cursor.turn(slots)?;
                    if cursor.page.is_none() {
                        break;
                    }
                }
                cursor.find_key();
                let key = cursors[at].0.key();
                if order.last().is_some_and(|next| cursors[*next].0.key() < key) {
                    let place = order.partition_point(|other| cursors[*other].0.key() > key);
                    order.insert(place, at);
                    break;
                }
            }
        }
        Ok(())
    }

    /// Calls `each` with pages that hold every entry of `parts` from `lower` on, and before
    /// `upper` if there is one, in key order across them, until it gives false.
    pub(super) fn merged(
        &self,
        parts: &[Part],
        lower: &[u8],
        upper: Option<&[u8]>,
        mut each: impl FnMut(&Page) -> Result<bool>,
    ) -> Result<()> {
        let mut page = Page::default();
        let mut more = true;
        self.entries_from(parts, lower, |entry| {
            if upper.is_some_and(|upper| entry_key(entry) >= upper) {
                return Ok(false);
            }
            page.insert(page.len(), entry);
            if page.data.len() >= PAGE_BYTES {
                more = each(&page)?;
                page = Page::default();
            }
            Ok(more)
        })?;
        if more && page.len() > 0 {
            each(&page)?;
        }
        Ok(())
    }
}

/// A place in the rows of a partition.
struct Cursor<'t> {
    tree: &'t Tree,
    /// None past the last page.
    page: Option<Arc<Page>>,
    at: usize,
    /// Where the key of the entry at `at` is in the page's data.
    key: std::ops::Range<usize>,
}

impl Cursor<'_> {
    /// Goes to the start of the next of `slots`.
    fn turn<'s>(&mut self, slots: &mut impl Iterator<Item = (&'s super::Key, &'s Arc<Slot>)>) -> Result<()> {
        self.at = 0;
        self.page = match slots.next() {
            Some((_, slot)) => Some(self.tree.page(slot)?),
            None => None,
        };
        Ok(())
    }

    /// Notes where the key of the entry at `at` is, which `key()` then gives.
    fn find_key(&mut self) {
        let page = self.page.as_ref().expect("a cursor that is compared has a page");
        let key = page.key(self.at);
        let start = key.as_ptr() as usize - page.data.as_ptr() as usize;
        self.key = start..start + key.len();
    }

    fn key(&self) -> &[u8] {
        let page = self.page.as_ref().expect("a cursor that is compared has a page");
        &page.data[self.key.clone()]
    }
}

#[cfg(test)]
mod tests {
    use super::super::crash::generator;
    use super::super::plan::{Choice, Plan};
    use super::super::{disk::Sim, Durability, Options, Put, Store};
    use super::*;
    use crate::native::{Expr, Op};
    use crate::record::Record;
    use crate::schema::{Index, Kind, Type};
    use crate::value::Value;

    /// Rows of a key of `region` and `id`, with a unique index on `region` and `code`.
    fn schema(divided: Option<(&str, usize)>) -> Arc<Schema> {
        let index = |fields: &[&str], unique| Index {
            fields: fields.iter().map(|field| field.to_string()).collect(),
            unique,
            filter: None,
        };
        let field = |name: &str| (name.to_string(), Type::new(Kind::Integer));
        Arc::new(Schema {
            fields: ["region", "id", "code", "qty"].map(field).to_vec(),
            key: vec!["region".to_string(), "id".to_string()],
            indexes: vec![index(&["region", "code"], true), index(&["qty"], false)],
            partition: divided.map(|(field, count)| Partition {
                field: field.to_string(),
                count,
            }),
            ..Schema::default()
        })
    }

    type Found = Vec<Vec<Value<'static>>>;

    fn scanned(table: &Table) -> Found {
        let mut found = Vec::new();
        table
            .scan(|_, row| {
                found.push(row.iter().map(Value::owned).collect());
                Ok(true)
            })
            .unwrap();
        found
    }

    /// The rows that a read with `tests` takes, tested as a stream tests them.
    fn read(table: &Table, tests: &[Expr], choice: &Choice) -> (Found, Option<usize>) {
        let plan = table.plan(tests, choice).unwrap();
        let mut found = Vec::new();
        let mut take = |record: &dyn Record| {
            let row: Vec<_> = (0..4).map(|at| record.get(at).owned()).collect();
            let layout = &table.layout;
            let passes = tests.iter().all(|test| {
                let row = crate::record::Row { layout, record: &row };
                matches!(crate::native::value(test, row), Some(Value::Bool(true)))
            });
            if passes {
                found.push(row);
            }
        };
        let (lower, upper) = match &plan {
            Plan::Index(lookup) => {
                let each = |record: &dyn Record| {
                    take(record);
                    Ok(true)
                };
                table.lookup(lookup, each).unwrap();
                return (found, plan.only());
            }
            Plan::Range(range) => range.bounds(),
            Plan::Scan(..) => (&[][..], None),
        };
        let each = |columns: &super::super::Columns<'_>| {
            (0..columns.rows()).for_each(|row| take(&columns.row(row)));
            Ok(true)
        };
        table.pages_within(plan.only(), lower, upper, each).unwrap();
        (found, plan.only())
    }

    /// A divided table gives what one that is not does, in the same order, for every read, as
    /// both are changed at random and the store is opened again.
    #[test]
    fn a_divided_table_reads_as_one_that_is_not() {
        let mut alone = 0;
        for seed in super::super::crash::runs(12) {
            let mut random = generator(seed);
            let sim = Sim::new();
            let mut opened = opened(&sim);
            for step in 0..400 {
                let (store, tables) = &opened;
                let row: Vec<Value<'static>> = [6, 60, 40, 9].map(|below| Value::Int(random(below) as i64)).to_vec();
                let put = [Put::Insert, Put::Update, Put::Upsert, Put::Upsert][random(4) as usize];
                let many: Vec<Vec<Value<'static>>> = (0..random(12))
                    .map(|_| [6, 60, 40, 9].map(|below| Value::Int(random(below) as i64)).to_vec())
                    .collect();
                let deletes = random(10) == 0;
                let results = tables.each_ref().map(|table| match deletes {
                    true => store
                        .transaction(|| {
                            let keys = many.iter().map(|row| table.key(row)).collect::<Result<Vec<_>>>()?;
                            store.delete_sorted(table, keys)
                        })
                        .map_err(|error| error.to_string()),
                    false => store
                        .put(table, row.clone().into(), put)
                        .map(|()| 0)
                        .map_err(|error| error.to_string()),
                });
                assert_eq!(results[0], results[1], "seed {seed}, step {step}");
                if random(60) == 0 {
                    if random(2) == 0 {
                        opened.0.checkpoint().unwrap();
                    }
                    drop(opened);
                    opened = self::opened(&sim);
                }
                if step % 10 != 0 {
                    continue;
                }
                let (_, [plain, divided]) = &opened;
                divided.check_indexes().unwrap();
                assert_eq!(scanned(plain), scanned(divided), "seed {seed}, step {step}");
                let mut tests = Vec::new();
                for _ in 0..random(3) {
                    let field = ["region", "id", "code", "qty"][random(4) as usize];
                    let op = [Op::Eq, Op::Eq, Op::Ge, Op::Lt][random(4) as usize];
                    let value = Expr::Int(random(20) as i64);
                    tests.push(Expr::Binary(
                        op,
                        Box::new(Expr::Column(field.to_string())),
                        Box::new(value),
                    ));
                }
                let expected = read(plain, &tests, &Choice::Scan).0;
                for choice in [Choice::Auto, Choice::Scan] {
                    let (found, only) = read(divided, &tests, &choice);
                    assert_eq!(found, expected, "seed {seed}, step {step}, {tests:?}");
                    alone += usize::from(only.is_some());
                }
            }
        }
        assert!(alone > 20, "{alone} reads took one partition");
    }

    fn opened(sim: &Arc<Sim>) -> (Store, [Arc<Table>; 2]) {
        let path = Some(std::path::Path::new("/store"));
        let store = Store::open_on(Arc::new(sim.clone()), path, Options::new(Durability::None)).unwrap();
        let tables = [None, Some(("region", 0))].map(schema);
        let [plain, divided] = tables;
        let tables = [
            store.table("plain", plain).unwrap(),
            store.table("divided", divided).unwrap(),
        ];
        (store, tables)
    }

    /// The count is that of the store's other tables, and a value of the field is in the same
    /// partition of each.
    #[test]
    fn the_tables_of_a_store_are_divided_alike() {
        let store = Store::open(None, Durability::None).unwrap();
        let first = store.table("first", schema(Some(("id", 5)))).unwrap();
        let second = store.table("second", schema(Some(("region", 0)))).unwrap();
        assert_eq!((first.parts.len(), second.parts.len()), (5, 5));
        for value in 0..50 {
            let key = |region, id| first.key(&[region, id].map(Value::Int)).unwrap();
            let parts = (
                first.part_of(&key(3, value)).unwrap(),
                second.part_of(&key(value, 9)).unwrap(),
            );
            assert_eq!(parts.0, parts.1);
        }
    }

    #[test]
    fn a_table_is_divided_by_a_field_of_its_key_and_unique_indexes() {
        let store = Store::open(None, Durability::None).unwrap();
        let fails = |field| store.table("t", schema(Some((field, 0)))).err().unwrap().to_string();
        assert_eq!(
            fails("qty"),
            "t: partition = \"qty\" needs qty in the key, which is region, id"
        );
        assert!(fails("id").starts_with("t: the unique index on region, code needs id,"));
    }
}

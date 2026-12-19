//! Versions of a store that other threads read, while the program's thread writes.
//!
//! Glossary:
//!   published  the tables as of one commit, which threads share. Only the program's
//!              thread makes one; see `Store::publish()`
//!   plain      a schema without its functions, which belong to the program's thread
//!   reading    the store of a thread that reads: one with tables of its own, whose pages
//!              are those of what was published
//!
//! A table is published only if it can be read without the program's functions, e.g. not
//! one with versions, whose rows `up` and `down` convert. What reads another has to run on
//! the program's thread.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use regex::Regex;

use super::{Durability, Indexed, Options, Pages, Store, Table, Tree};
use crate::record::Layout;
use crate::scalar;
use crate::schema::{Fill, Index, Kind, Schema, Type};
use crate::value::Value;

/// See the glossary.
pub struct Published {
    lsn: u64,
    /// The tables, by name.
    tables: Vec<Arc<Shared>>,
    /// Whether it has every table that the program declared.
    whole: bool,
}

/// A table of a `Published`.
struct Shared {
    name: String,
    id: u64,
    /// The same one for as long as the table is declared, by which a `Reading` knows it.
    schema: Arc<Plain>,
    rows: Pages,
    /// The entries of each index, in the schema's order.
    indexes: Vec<Pages>,
}

/// See the glossary.
pub(super) struct Plain {
    fields: Vec<(String, PlainType)>,
    strict: bool,
    key: Vec<String>,
    indexes: Vec<Index>,
}

struct PlainType {
    kind: PlainKind,
    optional: bool,
    min: Option<f64>,
    max: Option<f64>,
    matches: Option<Regex>,
    places: Option<u8>,
    default: Option<Value<'static>>,
}

enum PlainKind {
    Integer,
    Number,
    Text,
    Boolean,
    Any,
    Scalar(scalar::Kind),
    Enum(Arc<Vec<String>>),
    List(Box<PlainType>),
    Object(Box<Plain>),
}

/// Whether a value of `kind` within a row calls a function as it is checked.
fn called(kind: &Type) -> bool {
    kind.generated.is_some()
        || !kind.checks.is_empty()
        || matches!(kind.default, Some(Fill::Function(_) | Fill::Serial(_)))
}

impl Plain {
    /// The plain form of a table's schema. A stored list or object is checked again as it
    /// is read, so there is none if a function takes part in that.
    pub(super) fn of(schema: &Schema) -> Option<Plain> {
        let fields = schema.fields.iter().map(|(name, kind)| {
            // The functions of a table's own fields run only as a row is written.
            Some((name.clone(), PlainType::of(kind)?))
        });
        Some(Plain {
            fields: fields.collect::<Option<_>>()?,
            strict: schema.strict,
            key: schema.key.clone(),
            indexes: schema.indexes.clone(),
        })
    }

    /// `of()` for the schema of an object within a row.
    fn within(schema: &Schema) -> Option<Plain> {
        let calls = !schema.checks.is_empty() || schema.fields.iter().any(|(_, kind)| called(kind));
        match calls {
            true => None,
            false => Plain::of(schema),
        }
    }

    fn schema(&self) -> Schema {
        Schema {
            fields: self
                .fields
                .iter()
                .map(|(name, kind)| (name.clone(), kind.kind()))
                .collect(),
            strict: self.strict,
            key: self.key.clone(),
            indexes: self.indexes.clone(),
            ..Schema::default()
        }
    }
}

impl PlainType {
    fn of(from: &Type) -> Option<PlainType> {
        Some(PlainType {
            kind: match &from.kind {
                Kind::Integer => PlainKind::Integer,
                Kind::Number => PlainKind::Number,
                Kind::Text => PlainKind::Text,
                Kind::Boolean => PlainKind::Boolean,
                Kind::Any => PlainKind::Any,
                Kind::Scalar(kind) => PlainKind::Scalar(*kind),
                Kind::Enum(labels) => PlainKind::Enum(labels.clone()),
                Kind::List(item) if called(item) => return None,
                Kind::List(item) => PlainKind::List(Box::new(PlainType::of(item)?)),
                Kind::Object(schema) => PlainKind::Object(Box::new(Plain::within(schema)?)),
            },
            optional: from.optional,
            min: from.min,
            max: from.max,
            matches: from.matches.clone(),
            places: from.places,
            default: match &from.default {
                Some(Fill::Value(value)) => Some(value.clone()),
                _ => None,
            },
        })
    }

    fn kind(&self) -> Type {
        let kind = match &self.kind {
            PlainKind::Integer => Kind::Integer,
            PlainKind::Number => Kind::Number,
            PlainKind::Text => Kind::Text,
            PlainKind::Boolean => Kind::Boolean,
            PlainKind::Any => Kind::Any,
            PlainKind::Scalar(kind) => Kind::Scalar(*kind),
            PlainKind::Enum(labels) => Kind::Enum(labels.clone()),
            PlainKind::List(item) => Kind::List(Box::new(item.kind())),
            PlainKind::Object(schema) => Kind::Object(Rc::new(schema.schema())),
        };
        Type {
            optional: self.optional,
            min: self.min,
            max: self.max,
            matches: self.matches.clone(),
            places: self.places,
            default: self.default.clone().map(Fill::Value),
            ..Type::new(kind)
        }
    }
}

impl Store {
    /// The tables as they are now, or `last` if nothing was committed since it. Gives none
    /// for a store whose newest rows may not be shown yet or at all: a mirror, or one whose
    /// commits wait for mirrors. Gives `last` in a transaction, and once the log has failed,
    /// as the rows may then be undone or lost.
    ///
    /// NOTE: what it gives is shown to clients, so the log is synced before this is called.
    pub fn publish(&self, last: Option<&Arc<Published>>) -> Option<Arc<Published>> {
        if self.is_mirror() || self.options.confirm.count > 0 {
            return None;
        }
        let log = self.files.as_ref().and_then(|files| files.log.as_ref());
        if self.transaction.borrow().is_some() || log.is_some_and(|log| log.borrow().failed()) {
            return last.cloned();
        }
        let tables = self.tables.borrow();
        let shared: Vec<Arc<Shared>> = tables
            .values()
            .filter(|table| matches!(self.versioned(table), Ok(false)))
            .filter_map(|table| {
                let schema = table
                    .plain
                    .get_or_init(|| Plain::of(&table.schema).map(Arc::new))
                    .as_ref()?;
                let before = last.and_then(|last| last.find(&table.name));
                let same = before.filter(|before| before.is(schema, table));
                Some(same.cloned().unwrap_or_else(|| {
                    Arc::new(Shared {
                        name: table.name.clone(),
                        id: table.id,
                        schema: schema.clone(),
                        rows: table.tree.pages.borrow().clone(),
                        indexes: table
                            .indexes
                            .iter()
                            .map(|indexed| indexed.tree.pages.borrow().clone())
                            .collect(),
                    })
                }))
            })
            .collect();
        let whole = shared.len() == tables.len() && self.columns.borrow().is_empty();
        let unchanged = last.filter(|last| {
            last.whole == whole
                && last.tables.len() == shared.len()
                && last.tables.iter().zip(&shared).all(|(a, b)| Arc::ptr_eq(a, b))
        });
        Some(unchanged.cloned().unwrap_or_else(|| {
            Arc::new(Published {
                lsn: self.lsn.get(),
                tables: shared,
                whole,
            })
        }))
    }
}

impl Published {
    /// The last commit it holds.
    pub fn lsn(&self) -> u64 {
        self.lsn
    }

    /// Whether it has every table that the program declared.
    pub fn whole(&self) -> bool {
        self.whole
    }

    /// Whether it holds the table `name`.
    pub fn has(&self, name: &str) -> bool {
        self.find(name).is_some()
    }

    fn find(&self, name: &str) -> Option<&Arc<Shared>> {
        let at = self.tables.binary_search_by(|table| (*table.name).cmp(name)).ok()?;
        Some(&self.tables[at])
    }
}

impl Shared {
    /// Whether it holds what `table`, whose plain schema is `schema`, holds now.
    fn is(&self, schema: &Arc<Plain>, table: &Table) -> bool {
        Arc::ptr_eq(&self.schema, schema)
            && self.rows.same(&table.tree.pages.borrow())
            && self
                .indexes
                .iter()
                .zip(&table.indexes)
                .all(|(pages, indexed)| pages.same(&indexed.tree.pages.borrow()))
    }

    /// A table of the calling thread, with no rows.
    fn table(&self) -> Table {
        let schema = Rc::new(self.schema.schema());
        let position = |field: &String| schema.fields.iter().position(|(name, _)| name == field);
        let indexes = schema.indexes.iter().map(|index| Indexed {
            positions: index
                .fields
                .iter()
                .map(position)
                .collect::<Option<_>>()
                .expect("a schema's index names its fields"),
            tree: Tree::new(format!("{}: the index on {}", self.name, index.name())),
            index: index.clone(),
            built: Cell::new(true),
            fresh: Cell::new(false),
        });
        Table {
            name: self.name.clone(),
            id: self.id,
            tree: Tree::new(self.name.clone()),
            indexes: indexes.collect(),
            layout: Layout::named(schema.fields.iter().map(|(name, _)| name.clone())),
            upgraded: Cell::new(false),
            retired: Cell::new(false),
            plain: Default::default(),
            schema: schema.clone(),
        }
    }
}

/// The store of a thread that reads; see the glossary.
pub struct Reading {
    pub store: Rc<Store>,
    /// The plain schema that each table was made from, by which what was prepared for the
    /// table is known to fit it still.
    made: Vec<(String, Arc<Plain>)>,
}

impl Default for Reading {
    fn default() -> Reading {
        let store = Store::empty(Options::new(Durability::None));
        store.refusing.set(Some(false));
        Reading {
            store: Rc::new(store),
            made: Vec::new(),
        }
    }
}

impl Reading {
    /// Runs `body` with the store as `published` has it. The pages are let go after, as a
    /// write copies each page that a reader holds.
    pub fn of<T>(&mut self, published: &Published, body: impl FnOnce(&Rc<Store>) -> T) -> T {
        self.declare(published);
        let set = |empty: bool| {
            let tables = self.store.tables.borrow();
            for shared in &published.tables {
                let table = &tables[&shared.name];
                let pages = |pages: &Pages| if empty { Pages::default() } else { pages.clone() };
                *table.tree.pages.borrow_mut() = pages(&shared.rows);
                for (indexed, entries) in table.indexes.iter().zip(&shared.indexes) {
                    *indexed.tree.pages.borrow_mut() = pages(entries);
                }
            }
        };
        set(false);
        let result = body(&self.store);
        set(true);
        result
    }

    /// Makes the tables that differ from those of `published`, and drops those it lacks.
    fn declare(&mut self, published: &Published) {
        let same = self.made.len() == published.tables.len()
            && self
                .made
                .iter()
                .zip(&published.tables)
                .all(|((name, schema), shared)| *name == shared.name && Arc::ptr_eq(schema, &shared.schema));
        if same {
            return;
        }
        let mut tables = self.store.tables.borrow_mut();
        let before = std::mem::take(&mut *tables);
        for shared in &published.tables {
            let known = self.made.iter().find(|(name, _)| *name == shared.name);
            let kept = known.filter(|(_, schema)| Arc::ptr_eq(schema, &shared.schema));
            let table = match kept {
                Some(_) => before[&shared.name].clone(),
                None => Rc::new(shared.table()),
            };
            tables.insert(shared.name.clone(), table);
        }
        self.made = published
            .tables
            .iter()
            .map(|shared| (shared.name.clone(), shared.schema.clone()))
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::mpsc;

    use super::super::{disk, Put};
    use super::*;

    fn schema(extra: Vec<(String, Type)>) -> Rc<Schema> {
        let int = |name: &str| (name.to_string(), Type::new(Kind::Integer));
        let pad = ("pad".to_string(), Type::new(Kind::Text));
        Rc::new(Schema {
            fields: [vec![int("id"), int("n"), pad], extra].concat(),
            key: vec!["id".to_string()],
            indexes: vec![Index {
                fields: vec!["n".to_string()],
                unique: false,
                filter: None,
            }],
            ..Schema::default()
        })
    }

    fn row(id: i64, n: i64) -> crate::store::Row {
        vec![Value::Int(id), Value::Int(n), Value::Str("x".repeat(200).into())].into()
    }

    /// Threads read versions while the rows they read are written, checkpointed and
    /// compacted. Each commit moves an amount from a row to another, so every version has
    /// the same total, and its index holds what its rows give.
    #[test]
    fn threads_read_whole_commits_while_others_are_made() {
        let directory = std::env::temp_dir().join(format!("hawk-published-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let store = Store::open(Some(&directory), Durability::None).unwrap();
        let t = store.table("t", schema(Vec::new())).unwrap();
        let count = 1000;
        store
            .transaction(|| (0..count).try_for_each(|id| store.put(&t, row(id, 10), Put::Insert).map(drop)))
            .unwrap();
        std::thread::scope(|scope| {
            let senders: Vec<_> = (0..3)
                .map(|_| {
                    let (sender, versions) = mpsc::sync_channel::<Arc<Published>>(4);
                    scope.spawn(move || {
                        let mut reading = Reading::default();
                        for published in versions {
                            reading.of(&published, |store| {
                                let t = store.find("t").unwrap();
                                let (mut total, mut rows) = (0, 0);
                                t.scan(|_, row| {
                                    let Value::Int(n) = row[1] else {
                                        panic!("n is an integer")
                                    };
                                    (total, rows) = (total + n, rows + 1);
                                    Ok(true)
                                })
                                .unwrap();
                                assert_eq!((total, rows), (count * 10, count));
                                t.check_indexes().unwrap();
                            });
                        }
                    });
                    sender
                })
                .collect();
            let (mut last, mut seed) = (None, 7u64);
            let mut random = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % count as u64) as i64
            };
            let held = |id: i64| match store.get(&t, &t.key(&row(id, 0)).unwrap()).unwrap().unwrap()[1] {
                Value::Int(n) => n,
                _ => panic!("n is an integer"),
            };
            for step in 0..3000 {
                let (from, to) = (random(), random());
                store
                    .transaction(|| {
                        store.put(&t, row(from, held(from) - 1), Put::Update)?;
                        store.put(&t, row(to, held(to) + 1), Put::Update)
                    })
                    .unwrap();
                if step % 100 == 0 {
                    store.begin_checkpoint().unwrap();
                }
                if step % 10 == 0 {
                    last = store.publish(last.as_ref());
                    senders[step / 10 % 3].send(last.clone().unwrap()).unwrap();
                }
            }
        });
        drop(t);
        drop(store);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn what_did_not_change_is_published_once() {
        let store = Store::open_on(
            Arc::new(disk::Sim::new()),
            Some(Path::new("/s")),
            Options::new(Durability::None),
        );
        let store = store.unwrap();
        let a = store.table("a", schema(Vec::new())).unwrap();
        let _b = store.table("b", schema(Vec::new())).unwrap();
        let first = store.publish(None).unwrap();
        assert!(Arc::ptr_eq(&first, &store.publish(Some(&first)).unwrap()));
        let mut reading = Reading::default();
        let before = reading.of(&first, |store| store.find("a").unwrap());
        store.put(&a, row(1, 1), Put::Insert).unwrap();
        let second = store.publish(Some(&first)).unwrap();
        assert!(second.lsn() > first.lsn());
        assert!(Arc::ptr_eq(first.find("b").unwrap(), second.find("b").unwrap()));
        assert!(!Arc::ptr_eq(first.find("a").unwrap(), second.find("a").unwrap()));
        let rows = |reading: &mut Reading, published: &Published| {
            reading.of(published, |store| {
                // What was prepared for the table fits it still.
                assert!(Rc::ptr_eq(&store.find("a").unwrap(), &before));
                let mut rows = 0;
                before
                    .scan(|_, _| {
                        rows += 1;
                        Ok(true)
                    })
                    .unwrap();
                rows
            })
        };
        assert_eq!((rows(&mut reading, &second), rows(&mut reading, &first)), (1, 0));
    }

    #[test]
    fn rows_that_may_be_undone_or_lost_are_not_published() {
        let store = Store::open_on(
            Arc::new(disk::Sim::new()),
            Some(Path::new("/s")),
            Options::new(Durability::None),
        );
        let store = store.unwrap();
        let t = store.table("t", schema(Vec::new())).unwrap();
        let first = store.publish(None).unwrap();
        store
            .transaction(|| {
                store.put(&t, row(1, 1), Put::Insert)?;
                assert!(Arc::ptr_eq(&first, &store.publish(Some(&first)).unwrap()));
                Ok(())
            })
            .unwrap();
        let second = store.publish(Some(&first)).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        store.put(&t, row(2, 2), Put::Insert).unwrap();
        store.log_for_test().borrow().fail();
        assert!(Arc::ptr_eq(&second, &store.publish(Some(&second)).unwrap()));
    }

    #[test]
    fn a_table_whose_reads_call_a_function_is_not_published() {
        #[derive(Debug)]
        struct Check;
        impl crate::schema::Callback for Check {
            fn call(&self, _: Option<&Value<'_>>, _: &[(String, Value<'static>)]) -> anyhow::Result<Value<'static>> {
                Ok(Value::Bool(true))
            }
        }
        let checked = || Type {
            checks: vec![(None, Rc::new(Check))],
            ..Type::new(Kind::Integer)
        };
        let field = |kind: Type| vec![("more".to_string(), kind)];
        let within = Schema {
            fields: field(checked()),
            ..Schema::default()
        };
        let store = Store::open(None, Durability::None).unwrap();
        let tables = [
            ("field", checked()),
            ("list", Type::new(Kind::List(Box::new(checked())))),
            ("object", Type::new(Kind::Object(Rc::new(within)))),
            ("plain", Type::new(Kind::List(Box::new(Type::new(Kind::Integer))))),
        ];
        for (name, kind) in tables {
            store.table(name, schema(field(kind))).unwrap();
        }
        let published = store.publish(None).unwrap();
        let names: Vec<&str> = published.tables.iter().map(|table| &*table.name).collect();
        // A check of a field itself runs only as a row is written.
        assert_eq!(names, ["field", "plain"]);
    }
}

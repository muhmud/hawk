//! The catalog of a store as PostgreSQL has one, which clients such as `psql` read to list
//! the tables and describe them. Its tables are made from the schemas as a statement that
//! reads one is bound.
//!
//! NOTE: it has the columns that `psql` and common drivers ask for. One that is missing is
//! an error to a client, as a column of a table is.

use std::rc::Rc;
use std::sync::Arc;

use super::bind::Relation;
use super::value::text;
use super::{function, Type};
use crate::schema::{Fill, Schema};
use crate::value::Value;

/// A table of the store, to the catalog.
pub struct Described {
    pub name: String,
    pub schema: Arc<Schema>,
}

type Row = Vec<Value<'static>>;

/// The number of the first table. An index has one from `INDEXES`.
const TABLES: i64 = 16_384;
const INDEXES: i64 = 1 << 24;
const PUBLIC: i64 = 2200;
const CATALOG: i64 = 11;

/// The indexes of a table, the key first: its number, its name, its fields and whether it
/// is unique.
fn indexes(table: usize, described: &Described) -> Vec<(i64, String, Vec<String>, bool)> {
    let schema = &described.schema;
    let mut indexes = Vec::new();
    let number = |at: usize| INDEXES + (table as i64) * 256 + at as i64;
    if !schema.key.is_empty() {
        indexes.push((number(0), format!("{}_pkey", described.name), schema.key.clone(), true));
    }
    for (at, index) in schema.indexes.iter().enumerate() {
        let name = format!("{}_{}_idx", described.name, index.fields.join("_"));
        indexes.push((number(at + 1), name, index.fields.clone(), index.unique));
    }
    indexes
}

fn list(items: Vec<String>) -> String {
    items.join(", ")
}

fn int(value: i64) -> Value<'static> {
    Value::Int(value)
}

fn no() -> Value<'static> {
    Value::Bool(false)
}

fn yes() -> Value<'static> {
    Value::Bool(true)
}

/// What a column of `schema` is when a row has none.
fn default(schema: &Schema, at: usize) -> Option<String> {
    let kind = &schema.fields[at].1;
    Some(match kind.default.as_ref()? {
        Fill::Value(value @ (Value::Str(_) | Value::Scalar(_))) => format!("'{}'", value.text().replace('\'', "''")),
        Fill::Value(value) => value.text().into_owned(),
        Fill::Function(_) => "function()".to_string(),
        Fill::Serial(_) => "serial()".to_string(),
    })
}

/// The table `name` of the catalog of the store `database`, or of `information_schema`.
pub fn find(schema: Option<&str>, name: &str, database: &str, tables: &[Described]) -> Option<Relation> {
    let made = |columns: &[(&str, Type)], rows: Vec<Row>| {
        let columns = columns.iter().map(|(name, kind)| (name.to_string(), *kind)).collect();
        Some(Relation::Rows(columns, Rc::new(rows)))
    };
    let numbered = || {
        tables
            .iter()
            .enumerate()
            .map(|(at, table)| (TABLES + at as i64, at, table))
    };
    if schema == Some("information_schema") {
        return information(name, database, tables, &made);
    }
    use Type::{Bool, Int, Json, Text};
    match name {
        "pg_namespace" => made(
            &[("oid", Int), ("nspname", Text), ("nspowner", Int), ("nspacl", Text)],
            [
                (PUBLIC, "public"),
                (CATALOG, "pg_catalog"),
                (13_000, "information_schema"),
            ]
            .into_iter()
            .map(|(oid, name)| vec![int(oid), text(name), int(10), Value::Null])
            .collect(),
        ),
        "pg_database" => made(
            &[
                ("oid", Int),
                ("datname", Text),
                ("datdba", Int),
                ("encoding", Int),
                ("datlocprovider", Text),
                ("datistemplate", Bool),
                ("datallowconn", Bool),
                ("datcollate", Text),
                ("datctype", Text),
                ("daticulocale", Text),
                ("daticurules", Text),
                ("datacl", Text),
            ],
            vec![vec![
                int(1),
                text(database),
                int(10),
                int(6),
                text("c"),
                no(),
                yes(),
                text("C"),
                text("C"),
                Value::Null,
                Value::Null,
                Value::Null,
            ]],
        ),
        "pg_roles" | "pg_user" | "pg_authid" => made(
            &[
                ("oid", Int),
                ("rolname", Text),
                ("usename", Text),
                ("rolsuper", Bool),
                ("rolinherit", Bool),
                ("rolcreaterole", Bool),
                ("rolcreatedb", Bool),
                ("rolcanlogin", Bool),
                ("rolconnlimit", Int),
                ("rolvaliduntil", Type::Instant),
                ("rolreplication", Bool),
                ("rolbypassrls", Bool),
            ],
            vec![vec![
                int(10),
                text("hawk"),
                text("hawk"),
                no(),
                yes(),
                no(),
                no(),
                yes(),
                int(-1),
                Value::Null,
                no(),
                no(),
            ]],
        ),
        "pg_am" => made(
            &[("oid", Int), ("amname", Text), ("amtype", Text)],
            vec![
                vec![int(2), text("heap"), text("t")],
                vec![int(403), text("btree"), text("i")],
            ],
        ),
        "pg_settings" => made(&[("name", Text), ("setting", Text)], Vec::new()),
        "pg_class" => {
            let mut rows = Vec::new();
            let mut add = |oid: i64, name: &str, kind: &str, columns: usize, indexed: bool, checks: usize, am: i64| {
                rows.push(vec![
                    int(oid),
                    text(name),
                    int(PUBLIC),
                    int(0),
                    int(0),
                    int(10),
                    int(am),
                    int(oid),
                    int(0),
                    int(0),
                    Value::Float(-1.0),
                    int(0),
                    Value::Bool(indexed),
                    no(),
                    text("p"),
                    text(kind),
                    int(columns as i64),
                    int(checks as i64),
                    no(),
                    no(),
                    no(),
                    no(),
                    no(),
                    yes(),
                    text("d"),
                    no(),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ]);
            };
            for (oid, at, table) in numbered() {
                let indexes = indexes(at, table);
                add(
                    oid,
                    &table.name,
                    "r",
                    table.schema.fields.len(),
                    !indexes.is_empty(),
                    0,
                    2,
                );
                for (oid, name, fields, _) in indexes {
                    add(oid, &name, "i", fields.len(), false, 0, 403);
                }
            }
            made(
                &[
                    ("oid", Int),
                    ("relname", Text),
                    ("relnamespace", Int),
                    ("reltype", Int),
                    ("reloftype", Int),
                    ("relowner", Int),
                    ("relam", Int),
                    ("relfilenode", Int),
                    ("reltablespace", Int),
                    ("relpages", Int),
                    ("reltuples", Type::Float),
                    ("reltoastrelid", Int),
                    ("relhasindex", Bool),
                    ("relisshared", Bool),
                    ("relpersistence", Text),
                    ("relkind", Text),
                    ("relnatts", Int),
                    ("relchecks", Int),
                    ("relhasrules", Bool),
                    ("relhastriggers", Bool),
                    ("relhassubclass", Bool),
                    ("relrowsecurity", Bool),
                    ("relforcerowsecurity", Bool),
                    ("relispopulated", Bool),
                    ("relreplident", Text),
                    ("relispartition", Bool),
                    ("relacl", Text),
                    ("reloptions", Text.list()),
                    ("relpartbound", Text),
                ],
                rows,
            )
        }
        "pg_attribute" => {
            let mut rows = Vec::new();
            let mut add =
                |oid: i64, at: usize, name: &str, kind: Type, required: bool, default: bool, computed: bool| {
                    rows.push(vec![
                        int(oid),
                        text(name),
                        int(i64::from(kind.oid())),
                        int(at as i64 + 1),
                        int(i64::from(kind.size())),
                        int(-1),
                        Value::Bool(required),
                        Value::Bool(default),
                        no(),
                        text(""),
                        text(if computed { "s" } else { "" }),
                        int(0),
                        text("p"),
                        text(""),
                        int(-1),
                        Value::Null,
                        Value::Null,
                        yes(),
                        int(0),
                    ]);
                };
            for (oid, at, table) in numbered() {
                let fields = &table.schema.fields;
                for (place, (name, kind)) in fields.iter().enumerate() {
                    let default = default(&table.schema, place).is_some();
                    let computed = kind.generated.is_some();
                    add(
                        oid,
                        place,
                        name,
                        Type::of(&kind.kind),
                        !kind.optional,
                        default,
                        computed,
                    );
                }
                for (oid, _, names, _) in indexes(at, table) {
                    for (place, name) in names.iter().enumerate() {
                        let kind = fields.iter().find(|(known, _)| known == name);
                        let kind = kind.map_or(Type::Text, |(_, kind)| Type::of(&kind.kind));
                        add(oid, place, name, kind, false, false, false);
                    }
                }
            }
            made(
                &[
                    ("attrelid", Int),
                    ("attname", Text),
                    ("atttypid", Int),
                    ("attnum", Int),
                    ("attlen", Int),
                    ("atttypmod", Int),
                    ("attnotnull", Bool),
                    ("atthasdef", Bool),
                    ("attisdropped", Bool),
                    ("attidentity", Text),
                    ("attgenerated", Text),
                    ("attcollation", Int),
                    ("attstorage", Text),
                    ("attcompression", Text),
                    ("attstattarget", Int),
                    ("attacl", Text),
                    ("attfdwoptions", Text),
                    ("attislocal", Bool),
                    ("attndims", Int),
                ],
                rows,
            )
        }
        "pg_attrdef" => {
            let mut rows = Vec::new();
            for (oid, _, table) in numbered() {
                for at in 0..table.schema.fields.len() {
                    if let Some(default) = default(&table.schema, at) {
                        rows.push(vec![
                            int(oid * 1000 + at as i64),
                            int(oid),
                            int(at as i64 + 1),
                            text(default),
                        ]);
                    }
                }
            }
            made(&[("oid", Int), ("adrelid", Int), ("adnum", Int), ("adbin", Text)], rows)
        }
        "pg_index" | "pg_indexes" => {
            let mut rows = Vec::new();
            for (oid, at, table) in numbered() {
                for (place, (number, name, fields, unique)) in indexes(at, table).into_iter().enumerate() {
                    let primary = place == 0 && !table.schema.key.is_empty();
                    let known = |name: &String| {
                        let place = table.schema.fields.iter().position(|(known, _)| known == name);
                        Value::Int(place.map_or(0, |place| place as i64 + 1))
                    };
                    let definition = format!(
                        "CREATE {}INDEX {name} ON public.{} USING btree ({})",
                        if unique { "UNIQUE " } else { "" },
                        table.name,
                        list(fields.clone())
                    );
                    rows.push(vec![
                        int(number),
                        int(oid),
                        int(fields.len() as i64),
                        int(fields.len() as i64),
                        Value::Bool(unique),
                        Value::Bool(primary),
                        no(),
                        yes(),
                        no(),
                        yes(),
                        yes(),
                        no(),
                        no(),
                        Value::Array(fields.iter().map(known).collect()),
                        Value::Null,
                        Value::Null,
                        text("public"),
                        text(table.name.as_str()),
                        text(name),
                        text(definition),
                    ]);
                }
            }
            made(
                &[
                    ("indexrelid", Int),
                    ("indrelid", Int),
                    ("indnatts", Int),
                    ("indnkeyatts", Int),
                    ("indisunique", Bool),
                    ("indisprimary", Bool),
                    ("indisexclusion", Bool),
                    ("indimmediate", Bool),
                    ("indisclustered", Bool),
                    ("indisvalid", Bool),
                    ("indisready", Bool),
                    ("indisreplident", Bool),
                    ("indnullsnotdistinct", Bool),
                    ("indkey", Int.list()),
                    ("indexprs", Text),
                    ("indpred", Text),
                    ("schemaname", Text),
                    ("tablename", Text),
                    ("indexname", Text),
                    ("indexdef", Text),
                ],
                rows,
            )
        }
        "pg_constraint" => {
            let mut rows = Vec::new();
            for (oid, at, table) in numbered() {
                for (number, name, fields, _) in indexes(at, table).into_iter().take(1) {
                    if table.schema.key.is_empty() {
                        continue;
                    }
                    let known = |name: &String| {
                        let place = table.schema.fields.iter().position(|(known, _)| known == name);
                        Value::Int(place.map_or(0, |place| place as i64 + 1))
                    };
                    rows.push(vec![
                        int(number),
                        text(name),
                        int(PUBLIC),
                        text("p"),
                        int(oid),
                        int(0),
                        int(number),
                        int(0),
                        no(),
                        no(),
                        yes(),
                        Value::Array(fields.iter().map(known).collect()),
                        Value::Null,
                        text(format!("PRIMARY KEY ({})", list(fields))),
                    ]);
                }
            }
            made(
                &[
                    ("oid", Int),
                    ("conname", Text),
                    ("connamespace", Int),
                    ("contype", Text),
                    ("conrelid", Int),
                    ("confrelid", Int),
                    ("conindid", Int),
                    ("conparentid", Int),
                    ("condeferrable", Bool),
                    ("condeferred", Bool),
                    ("convalidated", Bool),
                    ("conkey", Int.list()),
                    ("confkey", Int.list()),
                    ("condef", Text),
                ],
                rows,
            )
        }
        "pg_type" => {
            let types = [
                (16, "bool", "B"),
                (17, "bytea", "U"),
                (19, "name", "S"),
                (20, "int8", "N"),
                (21, "int2", "N"),
                (23, "int4", "N"),
                (25, "text", "S"),
                (26, "oid", "N"),
                (700, "float4", "N"),
                (701, "float8", "N"),
                (1043, "varchar", "S"),
                (1082, "date", "D"),
                (1083, "time", "D"),
                (1114, "timestamp", "D"),
                (1184, "timestamptz", "D"),
                (1186, "interval", "T"),
                (1700, "numeric", "N"),
                (2950, "uuid", "U"),
                (3802, "jsonb", "U"),
            ];
            let lists = [
                (1000, 16),
                (1009, 25),
                (1016, 20),
                (1022, 701),
                (1231, 1700),
                (2951, 2950),
            ];
            let row = |oid: i64, name: &str, category: &str, element: i64, list: i64| {
                vec![
                    int(oid),
                    text(name),
                    int(CATALOG),
                    int(10),
                    int(i64::from(Type::of_oid(oid as u32).size())),
                    text("b"),
                    text(category),
                    text(","),
                    int(0),
                    int(element),
                    int(list),
                    int(0),
                    int(-1),
                    no(),
                    int(0),
                    text(if element == 0 {
                        name.to_string()
                    } else {
                        "array_in".to_string()
                    }),
                ]
            };
            let mut rows: Vec<Row> = types
                .iter()
                .map(|(oid, name, category)| {
                    let list = lists.iter().find(|(_, of)| of == oid).map_or(0, |(list, _)| *list);
                    row(*oid, name, category, 0, list)
                })
                .collect();
            rows.extend(lists.iter().map(|(list, of)| {
                let name = types.iter().find(|(oid, ..)| oid == of).map_or("", |(_, name, _)| name);
                row(*list, &format!("_{name}"), "A", *of, 0)
            }));
            made(
                &[
                    ("oid", Int),
                    ("typname", Text),
                    ("typnamespace", Int),
                    ("typowner", Int),
                    ("typlen", Int),
                    ("typtype", Text),
                    ("typcategory", Text),
                    ("typdelim", Text),
                    ("typrelid", Int),
                    ("typelem", Int),
                    ("typarray", Int),
                    ("typbasetype", Int),
                    ("typtypmod", Int),
                    ("typnotnull", Bool),
                    ("typcollation", Int),
                    ("typinput", Text),
                ],
                rows,
            )
        }
        "pg_tables" => made(
            &[
                ("schemaname", Text),
                ("tablename", Text),
                ("tableowner", Text),
                ("hasindexes", Bool),
            ],
            tables
                .iter()
                .map(|table| vec![text("public"), text(table.name.as_str()), text("hawk"), yes()])
                .collect(),
        ),
        // What hawk has none of.
        "pg_description" | "pg_shdescription" => made(
            &[
                ("objoid", Int),
                ("classoid", Int),
                ("objsubid", Int),
                ("description", Text),
            ],
            Vec::new(),
        ),
        "pg_collation" => made(
            &[
                ("oid", Int),
                ("collname", Text),
                ("collnamespace", Int),
                ("collencoding", Int),
            ],
            Vec::new(),
        ),
        "pg_inherits" => made(
            &[
                ("inhrelid", Int),
                ("inhparent", Int),
                ("inhseqno", Int),
                ("inhdetachpending", Bool),
            ],
            Vec::new(),
        ),
        "pg_enum" => made(
            &[
                ("oid", Int),
                ("enumtypid", Int),
                ("enumsortorder", Type::Float),
                ("enumlabel", Text),
            ],
            Vec::new(),
        ),
        "pg_range" => made(&[("rngtypid", Int), ("rngsubtype", Int)], Vec::new()),
        "pg_proc" => made(
            &[
                ("oid", Int),
                ("proname", Text),
                ("pronamespace", Int),
                ("prokind", Text),
                ("prorettype", Int),
                ("proargtypes", Json),
            ],
            Vec::new(),
        ),
        "pg_trigger" => made(
            &[
                ("oid", Int),
                ("tgrelid", Int),
                ("tgname", Text),
                ("tgenabled", Text),
                ("tgisinternal", Bool),
                ("tgparentid", Int),
                ("tgconstraint", Int),
                ("tgdeferrable", Bool),
                ("tginitdeferred", Bool),
            ],
            Vec::new(),
        ),
        "pg_rewrite" => made(
            &[
                ("oid", Int),
                ("rulename", Text),
                ("ev_class", Int),
                ("ev_enabled", Text),
                ("is_instead", Bool),
            ],
            Vec::new(),
        ),
        "pg_policy" => made(
            &[
                ("oid", Int),
                ("polname", Text),
                ("polrelid", Int),
                ("polpermissive", Bool),
                ("polroles", Int.list()),
                ("polqual", Text),
                ("polwithcheck", Text),
                ("polcmd", Text),
            ],
            Vec::new(),
        ),
        "pg_statistic_ext" => made(
            &[
                ("oid", Int),
                ("stxrelid", Int),
                ("stxname", Text),
                ("stxnamespace", Int),
                ("stxkind", Text.list()),
                ("stxstattarget", Int),
            ],
            Vec::new(),
        ),
        "pg_publication" => made(&[("oid", Int), ("pubname", Text), ("puballtables", Bool)], Vec::new()),
        "pg_publication_rel" => made(
            &[
                ("prpubid", Int),
                ("prrelid", Int),
                ("prqual", Text),
                ("prattrs", Int.list()),
            ],
            Vec::new(),
        ),
        "pg_publication_namespace" => made(&[("pnpubid", Int), ("pnnspid", Int)], Vec::new()),
        "pg_foreign_table" => made(&[("ftrelid", Int), ("ftserver", Int)], Vec::new()),
        "pg_foreign_server" => made(&[("oid", Int), ("srvname", Text)], Vec::new()),
        "pg_tablespace" => made(&[("oid", Int), ("spcname", Text)], Vec::new()),
        "pg_extension" => made(&[("oid", Int), ("extname", Text), ("extversion", Text)], Vec::new()),
        "pg_views" | "pg_matviews" => made(
            &[
                ("schemaname", Text),
                ("viewname", Text),
                ("matviewname", Text),
                ("definition", Text),
            ],
            Vec::new(),
        ),
        "pg_sequence" | "pg_sequences" => made(&[("seqrelid", Int), ("sequencename", Text)], Vec::new()),
        _ => None,
    }
}

type Made<'m> = &'m dyn Fn(&[(&str, Type)], Vec<Row>) -> Option<Relation>;

/// The table `name` of `information_schema`.
fn information(name: &str, database: &str, tables: &[Described], made: Made<'_>) -> Option<Relation> {
    use Type::{Int, Text};
    let words = |flag: bool| text(if flag { "YES" } else { "NO" });
    match name {
        "schemata" => made(
            &[("catalog_name", Text), ("schema_name", Text), ("schema_owner", Text)],
            vec![vec![text(database), text("public"), text("hawk")]],
        ),
        "tables" => made(
            &[
                ("table_catalog", Text),
                ("table_schema", Text),
                ("table_name", Text),
                ("table_type", Text),
                ("is_insertable_into", Text),
            ],
            tables
                .iter()
                .map(|table| {
                    vec![
                        text(database),
                        text("public"),
                        text(table.name.as_str()),
                        text("BASE TABLE"),
                        words(true),
                    ]
                })
                .collect(),
        ),
        "views" => made(
            &[
                ("table_catalog", Text),
                ("table_schema", Text),
                ("table_name", Text),
                ("view_definition", Text),
            ],
            Vec::new(),
        ),
        "columns" => {
            let mut rows = Vec::new();
            for table in tables {
                for (at, (name, kind)) in table.schema.fields.iter().enumerate() {
                    let of = Type::of(&kind.kind);
                    rows.push(vec![
                        text(database),
                        text("public"),
                        text(table.name.as_str()),
                        text(name.as_str()),
                        int(at as i64 + 1),
                        default(&table.schema, at).map_or(Value::Null, text),
                        words(kind.optional),
                        text(function::type_name(i64::from(of.oid()))),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        text(match of {
                            Type::Int => "int8",
                            Type::Float => "float8",
                            Type::Bool => "bool",
                            Type::Instant => "timestamptz",
                            Type::Timestamp => "timestamp",
                            of => function::type_name(i64::from(of.oid())),
                        }),
                        words(kind.generated.is_some()),
                        words(false),
                    ]);
                }
            }
            made(
                &[
                    ("table_catalog", Text),
                    ("table_schema", Text),
                    ("table_name", Text),
                    ("column_name", Text),
                    ("ordinal_position", Int),
                    ("column_default", Text),
                    ("is_nullable", Text),
                    ("data_type", Text),
                    ("character_maximum_length", Int),
                    ("numeric_precision", Int),
                    ("numeric_scale", Int),
                    ("udt_name", Text),
                    ("is_generated", Text),
                    ("is_identity", Text),
                ],
                rows,
            )
        }
        "table_constraints" | "key_column_usage" => {
            let mut rows = Vec::new();
            for table in tables.iter().filter(|table| !table.schema.key.is_empty()) {
                let columns = if name == "table_constraints" {
                    1
                } else {
                    table.schema.key.len()
                };
                for at in 0..columns {
                    rows.push(vec![
                        text(database),
                        text("public"),
                        text(format!("{}_pkey", table.name)),
                        text(database),
                        text("public"),
                        text(table.name.as_str()),
                        text("PRIMARY KEY"),
                        text(table.schema.key[at].as_str()),
                        int(at as i64 + 1),
                    ]);
                }
            }
            made(
                &[
                    ("constraint_catalog", Text),
                    ("constraint_schema", Text),
                    ("constraint_name", Text),
                    ("table_catalog", Text),
                    ("table_schema", Text),
                    ("table_name", Text),
                    ("constraint_type", Text),
                    ("column_name", Text),
                    ("ordinal_position", Int),
                ],
                rows,
            )
        }
        "referential_constraints" => made(
            &[
                ("constraint_schema", Text),
                ("constraint_name", Text),
                ("unique_constraint_name", Text),
            ],
            Vec::new(),
        ),
        _ => None,
    }
}

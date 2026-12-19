//! SQL over the tables of a store, for clients that speak PostgreSQL's protocol:
//! `serve("postgres://:5432"):store("shop", shop)`.
//!
//! Text goes through `bind`, which gives a `Statement` whose columns have names and types
//! before it runs, then through `script::sql`, which runs its `Plan` as the nodes of a
//! stream. No Lua is made of it.
//!
//! Glossary:
//!   bind      to find what the names of a statement mean, and the type of each part
//!   plan      the steps a query takes, each of which gives rows of a known width
//!   scope     the columns that the names of an expression can mean
//!   outer     a column of the query around a subquery, e.g. `o.id` in
//!             `exists (select 1 from items i where i.order_id = o.id)`
//!   unknown   the type of `'2024-03-01'`, `null` and `$1` until something beside them
//!             gives them one, e.g. the date in `day > '2024-03-01'`
//!   batch     the messages of a client up to the one that ends them, run as one
//!             transaction
//!
//! NOTE: tests have three values. One with a null is null, `not` of null is null, and
//! `where` keeps a row only if its test is true.

pub mod bind;
pub mod catalog;
pub mod connection;
pub mod expr;
pub mod function;
pub mod readers;
pub mod server;
pub mod value;

/// The type of an expression or a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    Unknown,
    Bool,
    Int,
    Float,
    Numeric,
    Text,
    Date,
    Time,
    /// A date and time without a zone.
    Timestamp,
    /// A moment, which PostgreSQL calls `timestamptz`.
    Instant,
    Interval,
    Uuid,
    Bytes,
    Json,
    /// Text that is one of the labels of a schema's `enum`.
    Label,
    /// A list of values of this type.
    List(&'static Type),
}

impl Type {
    /// The number PostgreSQL's catalog has for the type.
    pub fn oid(self) -> u32 {
        match self {
            Type::Bool => 16,
            Type::Bytes => 17,
            Type::Int => 20,
            Type::Unknown | Type::Text | Type::Label => 25,
            Type::Float => 701,
            Type::Date => 1082,
            Type::Time => 1083,
            Type::Timestamp => 1114,
            Type::Instant => 1184,
            Type::Interval => 1186,
            Type::Numeric => 1700,
            Type::Uuid => 2950,
            Type::Json => 3802,
            Type::List(of) => match of {
                Type::Bool => 1000,
                Type::Bytes => 1001,
                Type::Int => 1016,
                Type::Float => 1022,
                Type::Date => 1182,
                Type::Timestamp => 1115,
                Type::Instant => 1185,
                Type::Numeric => 1231,
                Type::Uuid => 2951,
                _ => 1009,
            },
        }
    }

    /// The type of a list of values of this type.
    pub fn list(self) -> Type {
        Type::List(match self {
            Type::Bool => &Type::Bool,
            Type::Bytes => &Type::Bytes,
            Type::Int => &Type::Int,
            Type::Float => &Type::Float,
            Type::Date => &Type::Date,
            Type::Timestamp => &Type::Timestamp,
            Type::Instant => &Type::Instant,
            Type::Numeric => &Type::Numeric,
            Type::Uuid => &Type::Uuid,
            _ => &Type::Text,
        })
    }

    /// The type of a parameter that a client says has type `oid`.
    pub fn of_oid(oid: u32) -> Type {
        match oid {
            16 => Type::Bool,
            17 => Type::Bytes,
            20 | 21 | 23 | 26 => Type::Int,
            700 | 701 => Type::Float,
            1082 => Type::Date,
            1083 => Type::Time,
            1114 => Type::Timestamp,
            1184 => Type::Instant,
            1186 => Type::Interval,
            1700 => Type::Numeric,
            2950 => Type::Uuid,
            114 | 3802 => Type::Json,
            1000 => Type::Bool.list(),
            1001 => Type::Bytes.list(),
            1005 | 1007 | 1016 => Type::Int.list(),
            1021 | 1022 => Type::Float.list(),
            1182 => Type::Date.list(),
            1115 => Type::Timestamp.list(),
            1185 => Type::Instant.list(),
            1231 => Type::Numeric.list(),
            2951 => Type::Uuid.list(),
            1009 | 1015 => Type::Text.list(),
            // 0 asks for the type to be found, as 705, `unknown`, does.
            0 | 705 => Type::Unknown,
            _ => Type::Text,
        }
    }

    /// The bytes of a value, or -1 where they differ.
    pub fn size(self) -> i16 {
        match self {
            Type::Bool => 1,
            Type::Date => 4,
            Type::Int | Type::Float | Type::Time | Type::Timestamp | Type::Instant => 8,
            Type::Interval | Type::Uuid => 16,
            _ => -1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Type::Unknown => "unknown",
            Type::Bool => "boolean",
            Type::Int => "bigint",
            Type::Float => "double precision",
            Type::Numeric => "numeric",
            Type::Text | Type::Label => "text",
            Type::Date => "date",
            Type::Time => "time without time zone",
            Type::Timestamp => "timestamp without time zone",
            Type::Instant => "timestamp with time zone",
            Type::Interval => "interval",
            Type::Uuid => "uuid",
            Type::Bytes => "bytea",
            Type::Json => "jsonb",
            Type::List(_) => "array",
        }
    }

    pub fn number(self) -> bool {
        matches!(self, Type::Int | Type::Float | Type::Numeric)
    }

    /// The type of a schema's field.
    pub fn of(kind: &crate::schema::Kind) -> Type {
        use crate::scalar::Kind as Scalar;
        use crate::schema::Kind;
        match kind {
            Kind::Integer => Type::Int,
            Kind::Number => Type::Float,
            Kind::Text => Type::Text,
            Kind::Enum(_) => Type::Label,
            Kind::Boolean => Type::Bool,
            Kind::Any | Kind::List(_) | Kind::Object(_) => Type::Json,
            Kind::Scalar(scalar) => match scalar {
                Scalar::Int128 | Scalar::Decimal => Type::Numeric,
                Scalar::Enum => Type::Label,
                Scalar::Money | Scalar::Ip => Type::Text,
                Scalar::Uuid => Type::Uuid,
                Scalar::Bytes => Type::Bytes,
                Scalar::Timestamp => Type::Instant,
                Scalar::DateTime => Type::Timestamp,
                Scalar::Date => Type::Date,
                Scalar::Time => Type::Time,
                Scalar::Duration => Type::Interval,
            },
        }
    }
}

/// An error with the code that PostgreSQL gives for it, which drivers act on, e.g. `23505`
/// for a row that breaks a unique index.
#[derive(Clone, Debug)]
pub struct SqlError {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for SqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SqlError {}

pub const SYNTAX: &str = "42601";
pub const UNSUPPORTED: &str = "0A000";
pub const NO_COLUMN: &str = "42703";
pub const AMBIGUOUS: &str = "42702";
pub const NO_TABLE: &str = "42P01";
pub const NO_FUNCTION: &str = "42883";
pub const MISMATCH: &str = "42804";
pub const GROUPING: &str = "42803";
pub const BAD_TEXT: &str = "22P02";
pub const OUT_OF_RANGE: &str = "22003";
pub const BY_ZERO: &str = "22012";
pub const CARDINALITY: &str = "21000";

pub fn fail(code: &'static str, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(SqlError {
        code,
        message: message.into(),
    })
}

pub fn unsupported(what: impl std::fmt::Display) -> anyhow::Error {
    fail(UNSUPPORTED, format!("{what} is not supported"))
}

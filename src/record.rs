use std::borrow::Cow;
use std::rc::Rc;

use crate::decimal::Decimal;
use crate::scalar::Scalar;
use crate::value::Value;

/// One row of a stream. Fields are addressed by 0-based position. Their names live in
/// the stream's `Layout`, unless `Layout::names_in_records()` says each record names its
/// own.
pub trait Record {
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The field at `position`, or `Value::Null` if the record is shorter than that.
    fn get(&self, position: usize) -> Value<'_>;

    /// Whether the record names its own fields, as a JSON object does.
    fn named(&self) -> bool {
        false
    }

    /// The name the record gives the field at `position`.
    fn name(&self, _position: usize) -> Option<&str> {
        None
    }

    /// The field the record calls `name`.
    fn field(&self, _name: &str) -> Option<Value<'_>> {
        None
    }

    /// The line the record was read as, if it is an unchanged row of a text source.
    fn line(&self) -> Option<&str> {
        None
    }
}

impl Record for Vec<Value<'_>> {
    fn len(&self) -> usize {
        self.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.as_slice().get(position).map_or(Value::Null, Value::borrowed)
    }
}

impl Record for std::sync::Arc<[Value<'_>]> {
    fn len(&self) -> usize {
        <[Value<'_>]>::len(self)
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.as_ref().get(position).map_or(Value::Null, Value::borrowed)
    }
}

/// An object is a record that names its own fields, and an array is one that does not.
/// Any other value is an empty record.
impl Record for Value<'_> {
    fn len(&self) -> usize {
        match self {
            Value::Array(items) => items.len(),
            Value::Object(fields) => fields.len(),
            _ => 0,
        }
    }

    fn get(&self, position: usize) -> Value<'_> {
        let value = match self {
            Value::Array(items) => items.get(position),
            Value::Object(fields) => fields.get(position).map(|(_, value)| value),
            _ => None,
        };
        value.map_or(Value::Null, Value::borrowed)
    }

    fn named(&self) -> bool {
        matches!(self, Value::Object(_))
    }

    fn name(&self, position: usize) -> Option<&str> {
        match self {
            Value::Object(fields) => fields.get(position).map(|(name, _)| name.as_str()),
            _ => None,
        }
    }

    fn field(&self, name: &str) -> Option<Value<'_>> {
        self.borrowed().field(name)
    }
}

/// A row that a stage holds on to after the call that pushed it, for a stage that holds
/// a few rows and lets go of some as it goes, as `tail` does. It reads as the record it
/// was copied from. Make one with a `Keeper`. A stage that holds every row uses
/// `rows::Rows`.
///
/// Its text is one allocation, its fields point into it, and its names are shared with
/// the rows kept before it that have the same names.
pub struct Kept {
    /// The line the record was read as, if any, then the text of every field that is
    /// not part of that line.
    text: Box<str>,
    fields: Box<[Packed]>,
    /// The names of the fields, if the record names its own.
    names: Option<Rc<[String]>>,
    /// Where the line is in `text`.
    line: Option<Span>,
}

/// A place in the text of a `Kept`: its start and its length.
type Span = (u32, u32);

/// One field of a `Kept`, in 16 bytes.
enum Packed {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(Span),
    Str(Span),
    /// A small decimal: its mantissa and scale.
    Decimal(i64, u8),
    /// Any other value, such as an array, an object or a scalar.
    Other(Box<Value<'static>>),
}

impl Kept {
    fn text(&self, (start, length): Span) -> &str {
        &self.text[start as usize..(start + length) as usize]
    }
}

impl Record for Kept {
    fn len(&self) -> usize {
        self.fields.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        match self.fields.get(position) {
            None | Some(Packed::Null) => Value::Null,
            Some(Packed::Bool(value)) => Value::Bool(*value),
            Some(Packed::Int(value)) => Value::Int(*value),
            Some(Packed::Float(value)) => Value::Float(*value),
            Some(Packed::Text(span)) => Value::Text(Cow::Borrowed(self.text(*span))),
            Some(Packed::Str(span)) => Value::Str(Cow::Borrowed(self.text(*span))),
            Some(Packed::Decimal(mantissa, scale)) => {
                Value::Scalar(Scalar::Decimal(Decimal::fit((*mantissa).into(), (*scale).into())))
            }
            Some(Packed::Other(value)) => value.borrowed(),
        }
    }

    fn named(&self) -> bool {
        self.names.is_some()
    }

    fn name(&self, position: usize) -> Option<&str> {
        self.names.as_ref()?.get(position).map(String::as_str)
    }

    fn field(&self, name: &str) -> Option<Value<'_>> {
        let position = self.names.as_ref()?.iter().position(|field| field == name)?;
        Some(self.get(position))
    }

    fn line(&self) -> Option<&str> {
        self.line.map(|span| self.text(span))
    }
}

/// Makes `Kept` rows, sharing the names of each with the row kept before it when they
/// are the same, as they are for every row of most sources.
#[derive(Default)]
pub struct Keeper {
    names: Option<Rc<[String]>>,
}

impl Keeper {
    /// A copy of `record` that borrows nothing.
    pub fn keep(&mut self, record: &dyn Record) -> Kept {
        let mut text = String::new();
        let line = record.line();
        if let Some(line) = line {
            text.push_str(line);
        }
        // Where the line is in memory, so that a field cut from it is not copied.
        let within = line.map(|line| line.as_ptr() as usize..line.as_ptr() as usize + line.len());
        let mut place = |field: &str| -> Option<Span> {
            let address = field.as_ptr() as usize;
            let start = match &within {
                Some(within) if within.start <= address && address + field.len() <= within.end => {
                    address - within.start
                }
                _ => {
                    text.push_str(field);
                    text.len() - field.len()
                }
            };
            Some((u32::try_from(start).ok()?, u32::try_from(field.len()).ok()?))
        };
        let other = |value: Value<'_>| Packed::Other(Box::new(value.owned()));
        let fields = (0..record.len())
            .map(|position| match record.get(position) {
                Value::Null => Packed::Null,
                Value::Bool(value) => Packed::Bool(value),
                Value::Int(value) => Packed::Int(value),
                Value::Float(value) => Packed::Float(value),
                Value::Text(field) => place(&field).map_or_else(|| other(Value::Text(field)), Packed::Text),
                Value::Str(field) => place(&field).map_or_else(|| other(Value::Str(field)), Packed::Str),
                Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => {
                    Packed::Decimal(small.mantissa(), small.scale())
                }
                value => other(value),
            })
            .collect();
        let names = record.named().then(|| {
            let same = self.names.as_ref().is_some_and(|names| {
                names.len() == record.len()
                    && names
                        .iter()
                        .enumerate()
                        .all(|(position, name)| record.name(position) == Some(name))
            });
            if !same {
                let names: Vec<String> = (0..record.len())
                    .map(|position| record.name(position).unwrap_or_default().to_string())
                    .collect();
                self.names = Some(names.into());
            }
            self.names.clone().expect("set above")
        });
        Kept {
            line: line.and_then(|line| Some((0, u32::try_from(line.len()).ok()?))),
            text: text.into_boxed_str(),
            fields,
            names,
        }
    }
}

/// What is known about the columns of a stream before its first row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    columns: Columns,
    /// Sets of column names that rows of the stream are known to have, when rows may
    /// differ. A `match` whose rules select `id, qty` and `id, price` gives both. The
    /// list need not cover every row.
    shapes: Vec<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
enum Columns {
    /// A known column may still be unnamed, e.g. `select { 1 }` on a CSV source without
    /// a header row gives one unnamed column.
    Known(Vec<Option<String>>),
    /// Neither names nor width are known, as for a CSV source without a header row.
    #[default]
    Unknown,
    /// Each record names its own fields, and records may differ, as for a JSON source.
    InRecords,
}

impl Layout {
    pub fn unknown() -> Self {
        Layout {
            columns: Columns::Unknown,
            shapes: Vec::new(),
        }
    }

    pub fn in_records() -> Self {
        Layout {
            columns: Columns::InRecords,
            shapes: Vec::new(),
        }
    }

    pub fn new(columns: Vec<Option<String>>) -> Self {
        Layout {
            columns: Columns::Known(columns),
            shapes: Vec::new(),
        }
    }

    pub fn named(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Layout::new(names.into_iter().map(|name| Some(name.into())).collect())
    }

    /// The columns, if they are the same for every row.
    pub fn columns(&self) -> Option<&[Option<String>]> {
        match &self.columns {
            Columns::Known(columns) => Some(columns),
            Columns::Unknown | Columns::InRecords => None,
        }
    }

    pub fn with_shapes(mut self, shapes: Vec<Vec<String>>) -> Self {
        self.shapes = shapes;
        self
    }

    pub fn shapes(&self) -> &[Vec<String>] {
        &self.shapes
    }

    pub fn names_in_records(&self) -> bool {
        self.columns == Columns::InRecords
    }

    pub fn name(&self, position: usize) -> Option<&str> {
        self.columns()?.get(position)?.as_deref()
    }

    /// The position of the first column called `name`.
    pub fn position(&self, name: &str) -> Option<usize> {
        self.columns()?
            .iter()
            .position(|column| column.as_deref() == Some(name))
    }
}

/// A record together with the layout of the stream it belongs to.
#[derive(Clone, Copy)]
pub struct Row<'a> {
    pub layout: &'a Layout,
    pub record: &'a dyn Record,
}

impl<'a> Row<'a> {
    /// The field called `name`, or `Value::Null` if there is none.
    pub fn named(&self, name: &str) -> Value<'a> {
        let field = match self.layout.names_in_records() {
            true => self.record.field(name),
            false => self.layout.position(name).map(|position| self.record.get(position)),
        };
        field.unwrap_or(Value::Null)
    }

    /// Whether the row has a field called `name`, which may hold a null.
    pub fn has(&self, name: &str) -> bool {
        match self.layout.names_in_records() {
            true => self.record.field(name).is_some(),
            false => self.layout.position(name).is_some(),
        }
    }

    pub fn at(&self, position: usize) -> Value<'a> {
        self.record.get(position)
    }

    /// The name of the field at `position`, from the record if it names its own fields
    /// and otherwise from the layout.
    pub fn name(&self, position: usize) -> Option<&'a str> {
        match self.layout.names_in_records() {
            true => self.record.name(position),
            false => self.layout.name(position),
        }
    }

    /// The row as one value: an object if any field has a name, and otherwise an array.
    /// An unnamed field of an object has its 1-based position as its name.
    pub fn fields(&self) -> Value<'static> {
        let count = self.record.len();
        if (0..count).all(|position| self.name(position).is_none()) {
            return Value::Array(Cow::Owned(
                (0..count).map(|position| self.at(position).owned()).collect(),
            ));
        }
        let field = |position: usize| {
            let name = self.name(position).map_or((position + 1).to_string(), str::to_string);
            (name, self.at(position).owned())
        };
        Value::Object(Cow::Owned((0..count).map(field).collect()))
    }

    /// The whole row: the line for an unchanged row of a text source, and `fields()` for
    /// any other.
    pub fn whole(&self) -> Value<'a> {
        match self.record.line() {
            Some(line) => Value::Text(Cow::Borrowed(line)),
            None => self.fields(),
        }
    }
}

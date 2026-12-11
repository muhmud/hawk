use crate::value::Value;

/// One row of a stream. Fields are addressed by 0-based position; names live in the
/// stream's `Layout`.
pub trait Record {
    fn len(&self) -> usize;

    /// The field at `position`, or `Value::Null` if the record is shorter than that.
    fn get(&self, position: usize) -> Value<'_>;
}

impl Record for Vec<Value<'_>> {
    fn len(&self) -> usize {
        self.len()
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.as_slice().get(position).map_or(Value::Null, Value::borrowed)
    }
}

/// The columns of a stream, fixed before its first row.
///
/// `columns` is `None` when the width is not known, which is the case for a source
/// without a header row. A known column may still be unnamed, e.g. `select { 1 }` on
/// such a source gives one unnamed column.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    columns: Option<Vec<Option<String>>>,
}

impl Layout {
    pub fn unknown() -> Self {
        Layout { columns: None }
    }

    pub fn new(columns: Vec<Option<String>>) -> Self {
        Layout { columns: Some(columns) }
    }

    pub fn named(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Layout::new(names.into_iter().map(|name| Some(name.into())).collect())
    }

    pub fn columns(&self) -> Option<&[Option<String>]> {
        self.columns.as_deref()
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
    /// The field in the column called `name`, or `Value::Null` if there is none.
    pub fn named(&self, name: &str) -> Value<'a> {
        self.layout
            .position(name)
            .map_or(Value::Null, |position| self.record.get(position))
    }

    pub fn at(&self, position: usize) -> Value<'a> {
        self.record.get(position)
    }
}

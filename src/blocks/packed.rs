//! Blocks as bytes, to send to another hawk, which holds them as they were held here.
//!
//! Glossary:
//!   packed  the bytes of one block: a tag, then its shape, its labels and its columns,
//!           or its rows one by one if it holds `rows::Rows`
//!
//! Numbers are little-endian, and counts are varints; see `store::codec`.
//!
//! NOTE: packed bytes come from outside hawk, so `push_packed()` checks all that the
//! rest of `blocks` relies on, e.g. that each code of a column has a word. Both ends of
//! a connection have to agree on the bytes, so a change needs a new `wire::MAGIC`.

use anyhow::{bail, ensure};

use super::*;
use crate::store::codec::{self, Reader};

const COLUMNS: u8 = 0;
const ROWS: u8 = 1;

impl Blocks {
    /// How many blocks there are, once `finish()` has been called.
    pub fn count(&self) -> usize {
        self.blocks.len()
    }

    /// How many rows the block at `place` holds, once `finish()` has been called.
    pub fn rows_of(&self, place: usize) -> usize {
        match &self.blocks[place] {
            Block::Columns(stored) => stored.rows,
            Block::Rows(rows) => rows.len(),
        }
    }

    /// The bytes of the block at `place`, once `finish()` has been called.
    pub fn packed(&self, place: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        match &self.blocks[place] {
            Block::Columns(stored) => {
                let columns = Columns::of(stored);
                let shape = &stored.shape;
                out.push(COLUMNS);
                codec::varint(&mut out, stored.rows as u64);
                codec::varint(&mut out, shape.width as u64);
                put_names(&mut out, shape.names.as_deref());
                out.push(shape.lined as u8);
                put_labels(&mut out, &stored.labels);
                for position in 0..shape.width + usize::from(shape.lined) {
                    put_column(&mut out, columns.held(position).expect("the block has the column"));
                }
                if let Some(error) = columns.failure() {
                    return Err(error);
                }
            }
            Block::Rows(rows) => {
                let mut labels = Labels::default();
                let mut body = Vec::new();
                for row in rows.iter() {
                    let names: Option<Vec<String>> = row.names().map(<[String]>::to_vec);
                    codec::varint(&mut body, row.len() as u64);
                    put_names(&mut body, names.as_deref());
                    for position in 0..row.len() {
                        rows::encode(&row.get(position), &mut body, &mut labels, None);
                    }
                }
                out.push(ROWS);
                codec::varint(&mut out, rows.len() as u64);
                put_labels(&mut out, &labels);
                out.extend_from_slice(&body);
            }
        }
        Ok(out)
    }

    /// What is needed to hold the block at `place` with its columns left in a store: its shape,
    /// labels and what is known of its columns. The rows have to be of one shape.
    pub fn head(&self, place: usize) -> Result<Vec<u8>> {
        let Block::Columns(stored) = &self.blocks[place] else {
            bail!("the rows of a block differ in shape");
        };
        let shape = &stored.shape;
        ensure!(!shape.lined, "a block of lines is not stored");
        let mut out = Vec::new();
        codec::varint(&mut out, stored.rows as u64);
        codec::varint(&mut out, shape.width as u64);
        put_names(&mut out, shape.names.as_deref());
        put_labels(&mut out, &stored.labels);
        stored
            .known
            .iter()
            .for_each(|known| put_known(&mut out, known.as_ref()));
        Ok(out)
    }

    /// How many columns the block at `place` has.
    pub fn width(&self, place: usize) -> usize {
        match &self.blocks[place] {
            Block::Columns(stored) => stored.shape.width,
            Block::Rows(_) => 0,
        }
    }

    /// The bytes of the column at `position` of the block at `place`, for a `Source`.
    pub fn packed_column(&self, place: usize, position: usize) -> Result<Vec<u8>> {
        let Block::Columns(stored) = &self.blocks[place] else {
            bail!("the rows of a block differ in shape");
        };
        let columns = Columns::of(stored);
        let mut out = Vec::new();
        put_column(&mut out, columns.held(position).context("the block lacks the column")?);
        match columns.failure() {
            Some(error) => Err(error),
            None => Ok(out),
        }
    }

    /// The value of the first row in the column at `position`, or null if there is no row.
    pub fn first(&self, position: usize) -> Result<Value<'static>> {
        match self.blocks.first() {
            None => Ok(Value::Null),
            Some(Block::Columns(stored)) => {
                let columns = Columns::of(stored);
                let value = columns.get(position, 0).owned();
                columns.failure().map_or(Ok(value), Err)
            }
            Some(Block::Rows(_)) => bail!("the rows of a block differ in shape"),
        }
    }

    /// The value of the last row in the column at `position`, or null if there is no row.
    pub fn last(&self, position: usize) -> Result<Value<'static>> {
        match self.blocks.last() {
            None => Ok(Value::Null),
            Some(Block::Columns(stored)) => {
                let columns = Columns::of(stored);
                let value = columns.get(position, stored.rows - 1).owned();
                columns.failure().map_or(Ok(value), Err)
            }
            Some(Block::Rows(_)) => bail!("the rows of a block differ in shape"),
        }
    }

    /// Has the block at `place` read the columns that memory lets go from `source`.
    pub fn read_from(&self, place: usize, source: Source) {
        if let Block::Columns(stored) = &self.blocks[place] {
            let _ = stored.source.set(source);
        }
    }

    /// Adds the block whose `head()` is `head`, and whose columns `source` gives.
    pub fn push_stored(&mut self, head: &[u8], source: Source) -> Result<()> {
        self.end_block()?;
        let mut reader = Reader::new(head);
        let reader = &mut reader;
        let rows = reader.varint()? as usize;
        ensure!((1..=BLOCK).contains(&rows), "a block has {rows} rows");
        let width = reader.count()?;
        let names = names(reader, width)?;
        let labels = labels(reader)?;
        let known = (0..width).map(|_| known(reader)).collect::<Result<_>>()?;
        self.blocks.push(Block::Columns(Arc::new(Stored {
            id: cache::number(),
            cache: self.cache,
            shape: Shape {
                width,
                names,
                lined: false,
            },
            rows,
            labels,
            known,
            kept: vec![spill::Kept::Empty; width],
            path: OnceLock::new(),
            source: OnceLock::from(source),
        })));
        Ok(())
    }

    /// Adds the block that `packed()` gave as `bytes`.
    pub fn push_packed(&mut self, bytes: &[u8]) -> Result<()> {
        self.end_block()?;
        let mut reader = Reader::new(bytes);
        let reader = &mut reader;
        match reader.byte()? {
            COLUMNS => {
                let rows = reader.varint()? as usize;
                ensure!((1..=BLOCK).contains(&rows), "a block has {rows} rows");
                let width = reader.count()?;
                let names = names(reader, width)?;
                let lined = reader.byte()? != 0;
                let labels = labels(reader)?;
                let columns = (0..width + usize::from(lined))
                    .map(|_| column(reader, rows, &labels))
                    .collect::<Result<Vec<_>>>()?;
                let shape = Shape { width, names, lined };
                if lined {
                    let lines = columns.last().expect("a lined block has the column of its lines");
                    ensure!(
                        matches!(lines.values, Values::Plain(..)) && lines.nulls.is_none(),
                        "the lines of a block are not text"
                    );
                }
                self.keep(Built {
                    shape,
                    rows,
                    columns,
                    labels,
                })?;
            }
            ROWS => {
                let count = reader.count()?;
                let labels = labels(reader)?;
                for _ in 0..count {
                    let width = reader.count()?;
                    let names = names(reader, width)?;
                    let mut input = reader.rest();
                    let before = input.len();
                    let values = (0..width)
                        .map(|_| rows::read::<true>(&mut input, &labels, "", 0).map(|value| value.owned()))
                        .collect::<Option<Vec<_>>>()
                        .context("a value of a row is damaged")?;
                    reader.take(before - input.len())?;
                    match names {
                        Some(names) => {
                            let fields: Vec<(String, Value)> = names.iter().cloned().zip(values).collect();
                            self.push(&Value::Object(fields.into()))?;
                        }
                        None => self.push(&values)?,
                    }
                }
                self.end_block()?;
            }
            tag => bail!("no block has the tag {tag}"),
        }
        ensure!(reader.rest().is_empty(), "a block has bytes after its end");
        Ok(())
    }
}

/// Writes whether rows name their own fields, and the names if they do.
fn put_names(out: &mut Vec<u8>, names: Option<&[String]>) {
    out.push(names.is_some() as u8);
    for name in names.unwrap_or_default() {
        codec::text(out, name);
    }
}

fn names(reader: &mut Reader<'_>, width: usize) -> Result<Option<Arc<[String]>>> {
    match reader.byte()? {
        0 => Ok(None),
        _ => (0..width)
            .map(|_| Ok(reader.text()?.to_string()))
            .collect::<Result<_>>()
            .map(Some),
    }
}

fn put_labels(out: &mut Vec<u8>, labels: &Labels) {
    codec::varint(out, labels.lists().count() as u64);
    for list in labels.lists() {
        codec::varint(out, list.len() as u64);
        list.iter().for_each(|label| codec::text(out, label));
    }
}

fn labels(reader: &mut Reader<'_>) -> Result<Labels> {
    let lists = (0..reader.count()?)
        .map(|_| (0..reader.count()?).map(|_| Ok(reader.text()?.to_string())).collect())
        .collect::<Result<_>>()?;
    Ok(Labels::of(lists))
}

fn put_numbers<T: Copy, const N: usize>(out: &mut Vec<u8>, numbers: &[T], bytes: fn(T) -> [u8; N]) {
    codec::varint(out, numbers.len() as u64);
    out.reserve(numbers.len() * N);
    numbers.iter().for_each(|number| out.extend_from_slice(&bytes(*number)));
}

fn numbers<T, const N: usize>(reader: &mut Reader<'_>, number: fn([u8; N]) -> T) -> Result<Vec<T>> {
    let count = reader.count()?;
    let bytes = reader.take(count * N)?;
    Ok(bytes.as_chunks::<N>().0.iter().map(|bytes| number(*bytes)).collect())
}

fn put_column(out: &mut Vec<u8>, column: &Column) {
    out.push(column.nulls.is_some() as u8);
    if let Some(nulls) = &column.nulls {
        nulls
            .words()
            .iter()
            .for_each(|word| out.extend_from_slice(&word.to_le_bytes()));
    }
    let typed = |typing: &Typing| (*typing == Typing::Typed) as u8;
    match &column.values {
        Values::Empty => out.push(0),
        Values::Int(values, typing) => {
            out.extend_from_slice(&[1, typed(typing)]);
            put_numbers(out, values, i64::to_le_bytes);
        }
        Values::Float(values) => {
            out.push(2);
            put_numbers(out, values, f64::to_le_bytes);
        }
        Values::Decimal(values, scale, typing) => {
            out.extend_from_slice(&[3, typed(typing), *scale]);
            put_numbers(out, values, i64::to_le_bytes);
        }
        Values::Bool(values) => {
            out.push(4);
            put_numbers(out, values, |value| [value as u8]);
        }
        Values::Coded { typing, words, codes } => {
            out.extend_from_slice(&[5, typed(typing)]);
            codec::varint(out, words.len() as u64);
            words.iter().for_each(|word| codec::text(out, word));
            put_numbers(out, codes, u16::to_le_bytes);
        }
        Values::Plain(texts, typing) => {
            out.extend_from_slice(&[6, typed(typing)]);
            codec::text(out, &texts.bytes);
            put_numbers(out, &texts.ends, u32::to_le_bytes);
        }
        Values::Encoded(bytes, ends) => {
            out.push(7);
            codec::varint(out, bytes.len() as u64);
            out.extend_from_slice(bytes);
            put_numbers(out, ends, u32::to_le_bytes);
        }
    }
}

fn put_known(out: &mut Vec<u8>, known: Option<&Known>) {
    let Some(Known { bounds, nulls }) = known else {
        return out.push(0);
    };
    out.push(1 + *nulls as u8);
    match bounds {
        None => out.push(0),
        Some(Bounds::Int(least, most)) => {
            out.push(1);
            [least, most]
                .iter()
                .for_each(|bound| out.extend_from_slice(&bound.to_le_bytes()));
        }
        Some(Bounds::Float(least, most)) => {
            out.push(2);
            [least, most]
                .iter()
                .for_each(|bound| out.extend_from_slice(&bound.to_le_bytes()));
        }
        Some(Bounds::Decimal(least, most, scale)) => {
            out.push(3);
            [least, most]
                .iter()
                .for_each(|bound| out.extend_from_slice(&bound.to_le_bytes()));
            out.extend_from_slice(&scale.to_le_bytes());
        }
        Some(Bounds::Text(least, most)) => {
            out.push(4);
            for bound in [least, most] {
                codec::varint(out, bound.len() as u64);
                out.extend_from_slice(bound);
            }
        }
    }
}

fn known(reader: &mut Reader<'_>) -> Result<Option<Known>> {
    fn number<const N: usize>(reader: &mut Reader<'_>) -> Result<[u8; N]> {
        Ok(reader.take(N)?.try_into()?)
    }
    let nulls = match reader.byte()? {
        0 => return Ok(None),
        nulls => nulls > 1,
    };
    let bounds = match reader.byte()? {
        0 => None,
        1 => Some(Bounds::Int(
            i64::from_le_bytes(number(reader)?),
            i64::from_le_bytes(number(reader)?),
        )),
        2 => Some(Bounds::Float(
            f64::from_le_bytes(number(reader)?),
            f64::from_le_bytes(number(reader)?),
        )),
        3 => Some(Bounds::Decimal(
            i128::from_le_bytes(number(reader)?),
            i128::from_le_bytes(number(reader)?),
            i64::from_le_bytes(number(reader)?),
        )),
        4 => Some(Bounds::Text(reader.bytes()?.to_vec(), reader.bytes()?.to_vec())),
        tag => bail!("no bounds have the tag {tag}"),
    };
    Ok(Some(Known { bounds, nulls }))
}

/// The column that `packed_column()` gave as `bytes`, of a block of `rows` rows.
pub(super) fn read_column(bytes: &[u8], rows: usize, labels: &Labels) -> Result<Column> {
    let mut reader = Reader::new(bytes);
    let read = column(&mut reader, rows, labels)?;
    ensure!(reader.rest().is_empty(), "a column has bytes after its end");
    Ok(read)
}

/// Reads a column of a block of `rows` rows.
fn column(reader: &mut Reader<'_>, rows: usize, labels: &Labels) -> Result<Column> {
    let nulls = match reader.byte()? {
        0 => None,
        _ => {
            let words = reader.take(rows.div_ceil(64) * 8)?.as_chunks().0.iter();
            let words = words.map(|word| u64::from_le_bytes(*word));
            Some(Bits::from_words(words.collect(), rows))
        }
    };
    let tag = reader.byte()?;
    let mut typing = || -> Result<Typing> {
        Ok(match reader.byte()? {
            0 => Typing::Untyped,
            _ => Typing::Typed,
        })
    };
    let (values, length) = match tag {
        0 => (Values::Empty, 0),
        1 => {
            let typing = typing()?;
            let values = numbers(reader, i64::from_le_bytes)?;
            let length = values.len();
            (Values::Int(values, typing), length)
        }
        2 => {
            let values = numbers(reader, f64::from_le_bytes)?;
            let length = values.len();
            (Values::Float(values), length)
        }
        3 => {
            let typing = typing()?;
            let scale = reader.byte()?;
            let values = numbers(reader, i64::from_le_bytes)?;
            let held = |mantissa: &i64| crate::decimal::Small::new(*mantissa, scale).is_some();
            ensure!(values.iter().all(held), "a decimal of a block is too large");
            let length = values.len();
            (Values::Decimal(values, scale, typing), length)
        }
        4 => {
            let values = numbers(reader, |[byte]: [u8; 1]| byte != 0)?;
            let length = values.len();
            (Values::Bool(values), length)
        }
        5 => {
            let typing = typing()?;
            let words = (0..reader.count()?)
                .map(|_| Ok(reader.text()?.to_string()))
                .collect::<Result<Vec<_>>>()?;
            let codes = numbers(reader, u16::from_le_bytes)?;
            ensure!(
                words.len() <= MOST_WORDS && codes.iter().all(|code| usize::from(*code) < words.len()),
                "a code of a block has no word"
            );
            let length = codes.len();
            (Values::Coded { typing, words, codes }, length)
        }
        6 => {
            let typing = typing()?;
            let bytes = reader.text()?.to_string();
            let ends = ends(reader, bytes.len())?;
            ensure!(
                ends.iter().all(|end| bytes.is_char_boundary(*end as usize)),
                "a text of a block ends inside a letter"
            );
            let length = ends.len();
            (Values::Plain(Texts { bytes, ends }, typing), length)
        }
        7 => {
            let bytes = reader.bytes()?.to_vec();
            let ends = ends(reader, bytes.len())?;
            let mut start = 0;
            for end in &ends {
                let end = *end as usize;
                ensure!(
                    rows::decoded(&bytes[start..end], labels).is_some(),
                    "a value of a block is damaged"
                );
                start = end;
            }
            let length = ends.len();
            (Values::Encoded(bytes, ends), length)
        }
        tag => bail!("no column has the tag {tag}"),
    };
    let present = rows - nulls.as_ref().map_or(0, Bits::count);
    ensure!(
        length == present,
        "a column of a block has {length} values for {present} rows"
    );
    Ok(Column::new(values, nulls))
}

/// Where each text or value ends among `length` bytes, in order.
fn ends(reader: &mut Reader<'_>, length: usize) -> Result<Vec<u32>> {
    let ends = numbers(reader, u32::from_le_bytes)?;
    ensure!(
        ends.is_sorted() && ends.last().is_none_or(|end| *end as usize <= length),
        "the ends of a block's values are out of order"
    );
    Ok(ends)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scalar::{self, Kind};

    fn held(rows: &[Value<'static>]) -> Blocks {
        let mut blocks = Blocks::default();
        rows.iter().for_each(|row| blocks.push(row).unwrap());
        blocks.finish().unwrap();
        blocks
    }

    fn rows(blocks: &Blocks) -> Vec<Vec<(Option<String>, Value<'static>)>> {
        let mut rows = Vec::new();
        blocks.visit(0, usize::MAX, &mut |record| {
            rows.push(
                (0..record.len())
                    .map(|at| (record.name(at).map(str::to_string), record.get(at).owned()))
                    .collect(),
            )
        });
        rows
    }

    fn object(fields: Vec<(&str, Value<'static>)>) -> Value<'static> {
        let fields: Vec<_> = fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect();
        Value::Object(fields.into())
    }

    /// A column of each encoding, with nulls in half of them, and blocks of rows whose
    /// shapes differ.
    fn samples() -> Vec<Blocks> {
        let labels = Arc::new(vec!["low".to_string(), "high".to_string()]);
        let level = |row: usize| scalar::enumerate(&labels, &Value::Str(["low", "high"][row % 2].into())).unwrap();
        let decimal = |row: usize| scalar::convert(Kind::Decimal, &Value::Str(format!("{row}.25").into())).unwrap();
        let row = |row: usize| {
            let or_null = |value: Value<'static>| if row.is_multiple_of(3) { Value::Null } else { value };
            object(vec![
                ("int", Value::Int(row as i64 - 50)),
                ("float", or_null(Value::Float(row as f64 / 8.0))),
                ("decimal", or_null(decimal(row))),
                ("bool", Value::Bool(row.is_multiple_of(2))),
                ("few", or_null(Value::Str(["é", "bb"][row % 2].into()))),
                ("many", Value::Str(format!("text ü {row}").into())),
                ("untyped", Value::Text(row.to_string().into())),
                ("level", or_null(level(row))),
                ("list", Value::Array(vec![Value::Int(row as i64), Value::Null].into())),
                ("none", Value::Null),
            ])
        };
        let mixed = |row: usize| match row % 2 {
            0 => object(vec![("a", Value::Int(row as i64)), ("level", level(row / 2))]),
            _ => object(vec![("b", Value::Text("7".into()))]),
        };
        vec![
            held(&(0..300).map(row).collect::<Vec<_>>()),
            held(&(0..40).map(mixed).collect::<Vec<_>>()),
            held(&[Value::Array(vec![Value::Int(1), Value::Null].into())]),
        ]
    }

    #[test]
    fn a_block_is_held_as_it_was_packed() {
        for blocks in samples() {
            let mut read = Blocks::default();
            for place in 0..blocks.count() {
                read.push_packed(&blocks.packed(place).unwrap()).unwrap();
            }
            assert_eq!(read.count(), blocks.count());
            assert_eq!(rows(&read), rows(&blocks));
        }
    }

    /// A block whose columns come from a source has the rows and the bounds it was stored with,
    /// and reads only the columns asked for.
    #[test]
    fn a_stored_block_reads_its_columns_from_its_source() {
        let blocks = &samples()[0];
        let asked = Arc::new(Mutex::new(Vec::new()));
        let columns: Vec<Vec<u8>> = (0..blocks.width(0))
            .map(|position| blocks.packed_column(0, position).unwrap())
            .collect();
        let told = asked.clone();
        let mut read = Blocks::default();
        read.push_stored(
            &blocks.head(0).unwrap(),
            Arc::new(move |position| {
                told.lock().unwrap().push(position);
                Ok(columns[position].clone())
            }),
        )
        .unwrap();
        let (Block::Columns(was), Block::Columns(is)) = (&blocks.blocks[0], &read.blocks[0]) else {
            panic!("the rows have one shape");
        };
        assert_eq!(is.known, was.known);
        assert_eq!(read.len(), blocks.len());
        assert_eq!(Columns::of(is).get(0, 7), Value::Int(-43));
        assert_eq!(*asked.lock().unwrap(), [0]);
        assert_eq!(rows(&read), rows(blocks));
        let mut failing = Blocks::default();
        let failure: Source = Arc::new(|_| bail!("the disk is gone"));
        failing.push_stored(&blocks.head(0).unwrap(), failure).unwrap();
        let columns = match &failing.blocks[0] {
            Block::Columns(stored) => Columns::of(stored),
            Block::Rows(_) => unreachable!(),
        };
        assert_eq!(columns.get(0, 7), Value::Null);
        assert!(columns.failure().unwrap().to_string().contains("gone"));
    }

    /// Bytes cut short fail, and changed bytes fail or are some other block, whose every
    /// value can be read.
    #[test]
    fn damaged_blocks_are_refused() {
        for blocks in samples() {
            let bytes = blocks.packed(0).unwrap();
            for cut in (0..bytes.len()).step_by(1 + bytes.len() / 500) {
                assert!(Blocks::default().push_packed(&bytes[..cut]).is_err(), "cut at {cut}");
            }
            for at in (0..bytes.len()).step_by(1 + bytes.len() / 2000) {
                for byte in [0, 1, 0x7f, 0xff] {
                    let mut changed = bytes.clone();
                    changed[at] = byte;
                    let mut read = Blocks::default();
                    if read.push_packed(&changed).is_ok() {
                        rows(&read);
                    }
                }
            }
        }
    }
}

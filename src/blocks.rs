//! Rows held by column, as `snapshot()` holds them, so that a stage that works on
//! columns takes them as a `Batch`.
//!
//! Glossary:
//!   block      up to `BLOCK` rows of the same shape, held column by column, or as
//!              `rows::Rows` when shapes change too often for columns to pay
//!   shape      what rows of a block share: their number of fields, the names of their
//!              fields if they name their own, and whether each has a line
//!   encoding   how one column of one block holds its values, chosen from them as they
//!              arrive, e.g. `Values::Int` for a column of whole numbers
//!   dense      holding a value for each row that is not null, as `Slice` does. A
//!              column with nulls finds a row's value by the nulls before it; see
//!              `Column::place()`
//!   source     what gives the bytes of a column of a block that a store holds on disk; see
//!              `Blocks::push_stored()`
//!   untyped    holding `Value::Text`, as a CSV field is. Such a column is held as
//!              numbers only when each value prints back as the text it was, e.g.
//!              `7` but not `007` or `+7`
//!
//! NOTE: `value()` gives each value as it arrived, and `column()` gives the values a
//! program sees, as `infer()` gives them. A CSV `Batch` gives the same, so a stage
//! treats a block as it treats a chunk of CSV.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex, OnceLock};

use anyhow::{Context, Result};

use crate::bits::Bits;
use crate::chunks::{self, Outcome};
use crate::decimal::{Decimal, MANTISSA};
use crate::native;
use crate::partial::{self, Of, Partial};
use crate::record::{Layout, Record};
use crate::rows::{self, Rows};
use crate::scalar::{Labels, Scalar};
use crate::stage::{Batch, Bounds, Coded, Compiled, Known, Slice, Stage, Summary, NULL_CODE};
use crate::value::Value;

pub(crate) mod cache;
mod packed;
mod spill;

use cache::Cache;
pub use cache::{held, set_budget, set_directory};

/// Gives the bytes of the column at a position, as `Blocks::packed_column()` gave them.
pub type Source = Arc<dyn Fn(usize) -> Result<Vec<u8>> + Send + Sync>;

/// The most rows a block holds.
pub const BLOCK: usize = 65_536;

/// The bytes of values past which a block ends early, and how many rows are added
/// between looks.
const LARGEST: usize = 128 << 20;
const LOOKED: usize = 256;

/// The fewest rows a block of columns ends with when a row of another shape arrives.
/// A block with fewer is held as rows, so that rows whose shapes keep changing do not
/// make many small blocks.
const SMALL: usize = 256;

/// Rows held in blocks, in the order they arrived.
pub struct Blocks {
    blocks: Vec<Block>,
    building: Option<Building>,
    /// About the bytes of the values in `blocks`.
    bytes: usize,
    cache: &'static Cache,
}

impl Default for Blocks {
    fn default() -> Blocks {
        Blocks {
            blocks: Vec::new(),
            building: None,
            bytes: 0,
            cache: cache::global(),
        }
    }
}

pub enum Block {
    Columns(Arc<Stored>),
    Rows(Rows),
}

impl Blocks {
    /// Starts building a block of `shape`, which differs from the one being built, if any.
    fn refit(&mut self, shape: Shape) -> Result<()> {
        match &mut self.building {
            Some(Building::Columns(building)) if building.shape != shape => {
                let rows = building.rows;
                let Some(Building::Columns(building)) = self.building.take() else {
                    unreachable!("matched above");
                };
                match rows < SMALL {
                    // The rows so far are copied into `Rows`, and the new one follows them.
                    true => {
                        let columns = building.finish().view(self.cache);
                        let mut held = Rows::default();
                        for row in 0..columns.block.rows {
                            held.push(&columns.row(row));
                        }
                        self.building = Some(Building::Rows(held));
                    }
                    false => {
                        self.keep(building.finish())?;
                        self.building = Some(Building::Columns(Builder::new(shape)));
                    }
                }
            }
            Some(_) => {}
            None => self.building = Some(Building::Columns(Builder::new(shape))),
        }
        Ok(())
    }

    /// Adds a copy of `record`.
    pub fn push(&mut self, record: &dyn Record) -> Result<()> {
        let refit = match &self.building {
            Some(Building::Columns(building)) => !building.shape.fits(record),
            Some(Building::Rows(_)) => false,
            None => true,
        };
        if refit {
            self.refit(Shape::of(record))?;
        }
        let rows = match self.building.as_mut().expect("set by refit()") {
            Building::Columns(building) => {
                building.push(record);
                building.rows
            }
            Building::Rows(rows) => {
                rows.push(record);
                rows.len()
            }
        };
        if rows == BLOCK || rows.is_multiple_of(LOOKED) && self.building_bytes() > LARGEST {
            self.end_block()?;
        }
        Ok(())
    }

    /// About the bytes of the values held, before any are written to files.
    pub fn bytes(&self) -> usize {
        self.bytes + self.building_bytes()
    }

    fn building_bytes(&self) -> usize {
        match &self.building {
            Some(Building::Columns(building)) => building.bytes(),
            Some(Building::Rows(rows)) => rows.bytes(),
            None => 0,
        }
    }

    /// Ends the block being built, after the last row.
    pub fn finish(&mut self) -> Result<()> {
        self.end_block()
    }

    fn end_block(&mut self) -> Result<()> {
        match self.building.take() {
            Some(Building::Columns(building)) => self.keep(building.finish())?,
            Some(Building::Rows(rows)) => {
                self.bytes += rows.bytes();
                self.blocks.push(Block::Rows(rows));
            }
            None => {}
        }
        Ok(())
    }

    /// Gives the columns of `built` to the cache, which may write them to a file.
    fn keep(&mut self, built: Built) -> Result<()> {
        self.bytes += built.columns.iter().map(bytes).sum::<usize>();
        let (stored, columns) = built.store(self.cache);
        self.cache.insert(&stored, columns)?;
        self.blocks.push(Block::Columns(stored));
        Ok(())
    }

    /// The rows of a chunk that a thread parsed, held in blocks.
    pub fn of(rows: &impl chunks::Rows) -> Result<Blocks> {
        struct Holding(Blocks);
        impl Stage for Holding {
            fn start(&mut self, _layout: &Layout) -> Result<()> {
                Ok(())
            }
            fn push(&mut self, record: &dyn Record) -> Result<()> {
                self.0.push(record)
            }
            fn finish(&mut self) -> Result<()> {
                Ok(())
            }
        }
        let mut holding = Holding(Blocks::default());
        for row in 0..rows.len() {
            rows.push(row, 0, &mut holding)?;
        }
        holding.0.finish()?;
        Ok(holding.0)
    }

    /// Adds the blocks of `other` after the rows held so far.
    pub fn append(&mut self, other: Blocks) -> Result<()> {
        self.end_block()?;
        self.bytes += other.bytes;
        self.blocks.extend(other.blocks);
        Ok(())
    }

    /// How many rows are held, once `finish()` has been called.
    pub fn len(&self) -> usize {
        self.blocks
            .iter()
            .map(|block| match block {
                Block::Columns(stored) => stored.rows,
                Block::Rows(rows) => rows.len(),
            })
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Calls `f` with each of `count` rows from row `start`, once `finish()` has been
    /// called.
    pub fn visit(&self, mut start: usize, mut count: usize, f: &mut dyn FnMut(&dyn Record)) {
        for block in &self.blocks {
            if count == 0 {
                break;
            }
            let rows = match block {
                Block::Columns(stored) => stored.rows,
                Block::Rows(rows) => rows.len(),
            };
            if start >= rows {
                start -= rows;
                continue;
            }
            let end = rows.min(start + count);
            match block {
                Block::Columns(stored) => {
                    let columns = Columns::of(stored);
                    for row in start..end {
                        f(&columns.row(row));
                    }
                }
                Block::Rows(held) => {
                    for row in start..end {
                        f(&held.get(row));
                    }
                }
            }
            count -= end - start;
            start = 0;
        }
    }

    #[cfg(test)]
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Gives every row to `stage`, the rows having `layout`. A block of columns is
    /// offered to `skips()` and then to `batch()` when its rows have the fields of
    /// `layout` by position, as the columns a stage knows of then are those of the
    /// block. A block's columns are fetched only if `skips()` does not pass over it, and
    /// only those that are asked for.
    ///
    /// When the stages say what a thread may work out (`partial()`, `compiled()` or
    /// `tests()`), threads work it out of such blocks, and the blocks are given to the
    /// stages in order, as `chunks::read()` gives chunks.
    pub fn replay(&self, stage: &mut dyn Stage, layout: &Layout) -> Result<()> {
        self.replay_on(stage, layout, crate::format::threads())
    }

    /// `replay()` with at most `threads` threads.
    pub fn replay_on(&self, stage: &mut dyn Stage, layout: &Layout, threads: usize) -> Result<()> {
        let width = layout.columns().map(<[_]>::len);
        let whole = |stored: &Stored| stored.shape.names.is_none() && Some(stored.shape.width) == width;
        let named = layout.names_in_records();
        let compiled = stage.compiled();
        let tests = match (&compiled, named) {
            (Some(compiled), true) => compiled.tests.clone(),
            _ => stage.tests(),
        };
        let partial = stage.partial().filter(|partial| partial.by_name == named);
        let names = named.then(|| match &partial {
            Some(partial) => partial.names.clone(),
            None => {
                let mut names = Vec::new();
                for name in tests.iter().flat_map(native::columns) {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                names
            }
        });
        let work = Work {
            partial,
            compiled,
            tests,
            layout,
            names: names.map(|names| (Layout::named(names.clone()), names)),
        };
        if threads < 2 || (work.partial.is_none() && work.compiled.is_none() && work.tests.is_empty()) {
            for block in &self.blocks {
                crate::io::check()?;
                match block {
                    Block::Columns(stored) => {
                        let whole = whole(stored);
                        if !(whole && stage.skips(&**stored)) {
                            replay(&Columns::of(stored), whole, stage)?;
                        }
                    }
                    Block::Rows(rows) => push(rows, stage)?,
                }
                if stage.done() {
                    break;
                }
            }
            return Ok(());
        }
        let stopped = || "a thread that replays a snapshot stopped";
        std::thread::scope(|scope| -> Result<()> {
            let (jobs, taken) = mpsc::sync_channel::<(usize, Arc<Stored>)>(threads);
            let taken = Arc::new(Mutex::new(taken));
            let (results, finished) = mpsc::channel::<(usize, Columns, Outcome)>();
            for _ in 0..threads {
                let (taken, results, work) = (taken.clone(), results.clone(), &work);
                let stopper = crate::io::Stopper::obeyed();
                scope.spawn(move || {
                    stopper.obey();
                    loop {
                        let job = taken.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).recv();
                        let Ok((number, stored)) = job else {
                            return;
                        };
                        let columns = Columns::of(&stored);
                        // NOTE: a thread that panicked would leave the replay waiting for its
                        // block, so a panic leaves the block to the stages.
                        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.outcome(&columns)))
                            .unwrap_or(Outcome::All);
                        if results.send((number, columns, outcome)).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(results);
            // What becomes of each block: `None` to skip it, `Some(true)` when a thread
            // works on it, and `Some(false)` when the stages take it here.
            let mut kinds: Vec<Option<bool>> = Vec::with_capacity(self.blocks.len());
            let mut early = HashMap::new();
            for next in 0..self.blocks.len() {
                crate::io::check()?;
                while kinds.len() < self.blocks.len() && kinds.len() - next < threads + 1 {
                    let number = kinds.len();
                    kinds.push(match &self.blocks[number] {
                        Block::Columns(stored) if named && stored.shape.names.is_some() => {
                            jobs.send((number, stored.clone())).context(stopped())?;
                            Some(true)
                        }
                        Block::Columns(stored) if !named && whole(stored) => match stage.skips(&**stored) {
                            true => None,
                            false => {
                                jobs.send((number, stored.clone())).context(stopped())?;
                                Some(true)
                            }
                        },
                        _ => Some(false),
                    });
                }
                match (kinds[next], &self.blocks[next]) {
                    (None, _) => {}
                    (Some(false), Block::Columns(stored)) => replay(&Columns::of(stored), false, stage)?,
                    (Some(false), Block::Rows(rows)) => push(rows, stage)?,
                    (Some(true), _) => {
                        let (columns, outcome) = loop {
                            if let Some(done) = early.remove(&next) {
                                break done;
                            }
                            let (number, columns, outcome) = finished.recv().context(stopped())?;
                            early.insert(number, (columns, outcome));
                        };
                        take(&columns, outcome, !named, stage)?;
                        if let Some(error) = columns.failure() {
                            return Err(error);
                        }
                    }
                }
                if stage.done() {
                    break;
                }
            }
            Ok(())
        })
    }
}

/// What the stages say a thread may work out of a block.
struct Work<'a> {
    partial: Option<Partial>,
    compiled: Option<Compiled>,
    tests: Vec<native::Expr>,
    layout: &'a Layout,
    /// For rows that name their own fields, the fields that `partial` and `tests` read
    /// by position, as `json::lines::Ndjson` has them, and a layout of them.
    names: Option<(Layout, Vec<String>)>,
}

impl Work<'_> {
    fn outcome(&self, columns: &Columns) -> Outcome {
        let Some((tests, names)) = &self.names else {
            return self.positional(columns);
        };
        let Some(named) = Named::of(columns, names) else {
            return Outcome::All;
        };
        if let Some(tally) = self
            .partial
            .as_ref()
            .and_then(|partial| partial::tally(partial, &named))
        {
            return Outcome::Tally(tally);
        }
        match &self.compiled {
            Some(compiled) => chunks::written(&named, compiled, tests, self.layout),
            None => chunks::chosen(&named, &self.tests, tests),
        }
    }

    fn positional(&self, columns: &Columns) -> Outcome {
        if let Some(partial) = &self.partial {
            // A grouping by keys takes a block's coded columns faster in `batch()` than
            // threads tally it, so a thread only fetches the columns it reads.
            if !partial.keys.is_empty() {
                let read = partial.aggregates.iter().filter_map(|(_, of)| match of {
                    Of::Column(position) => Some(*position),
                    _ => None,
                });
                for position in partial.keys.iter().copied().chain(read) {
                    columns.held(position);
                }
                return Outcome::All;
            }
            if let Some(tally) = partial::tally(partial, columns) {
                return Outcome::Tally(tally);
            }
        }
        match &self.compiled {
            Some(compiled) => chunks::written(columns, compiled, self.layout, self.layout),
            None => chunks::chosen(columns, &self.tests, self.layout),
        }
    }
}

/// Gives `stage` what a thread worked out of `columns`, or else the block's rows, as a
/// batch if `whole`.
fn take(columns: &Columns, outcome: Outcome, whole: bool, stage: &mut dyn Stage) -> Result<()> {
    match outcome {
        Outcome::Tally(tally) if stage.merge(&tally)? => Ok(()),
        Outcome::Written(written) => stage.write(written),
        Outcome::Chosen(chosen) => {
            let Some((_, passed)) = chosen.first().copied() else {
                return Ok(());
            };
            if whole && stage.batches() && chosen.iter().all(|(_, known)| *known == passed) {
                let rows: Vec<u32> = chosen.iter().map(|(row, _)| *row).collect();
                if stage.batch_passed(&*crate::stage::picked(columns, &rows), passed)? {
                    return Ok(());
                }
            }
            for (row, passed) in chosen {
                stage.push_passed(&columns.row(row as usize), passed)?;
                if stage.done() {
                    break;
                }
            }
            Ok(())
        }
        Outcome::Tally(_) | Outcome::All | Outcome::Again | Outcome::Held(_) => replay(columns, whole, stage),
    }
}

/// A block of rows that name their own fields as a batch, whose column at a position is
/// the field called by the name at that position of the names it was made with.
struct Named<'a> {
    columns: &'a Columns,
    /// The block's column of each name.
    places: Vec<usize>,
}

impl<'a> Named<'a> {
    /// `None` when a name is not a field of the block's rows.
    fn of(columns: &'a Columns, names: &[String]) -> Option<Named<'a>> {
        let fields = columns.block.shape.names.as_ref()?;
        let places = names
            .iter()
            .map(|name| fields.iter().position(|field| field == name))
            .collect::<Option<_>>()?;
        Some(Named { columns, places })
    }
}

impl Batch for Named<'_> {
    fn rows(&self) -> usize {
        self.columns.block.rows
    }

    fn column(&self, position: usize) -> Result<Slice<'_>> {
        Batch::column(self.columns, self.places[position])
    }

    fn value(&self, position: usize, row: usize) -> Value<'_> {
        self.columns.get(self.places[position], row)
    }

    fn is_null(&self, position: usize, row: usize) -> bool {
        self.columns.is_null(self.places[position], row)
    }

    fn nulls(&self, position: usize) -> Option<Bits> {
        self.columns.nulls(self.places[position])
    }

    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        stage.push(&self.columns.row(row))
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
        f(&self.columns.row(row))
    }

    fn codes(&self, position: usize) -> Option<Coded<'_>> {
        self.columns.codes(self.places[position])
    }
}

/// Pushes rows held as rows.
fn push(rows: &Rows, stage: &mut dyn Stage) -> Result<()> {
    for row in rows.iter() {
        stage.push(&row)?;
        if stage.done() {
            break;
        }
    }
    Ok(())
}

/// Gives the rows of `columns` to `stage`, as a batch if `whole` and the stage takes it.
fn replay(columns: &Columns, whole: bool, stage: &mut dyn Stage) -> Result<()> {
    if whole && stage.batch(columns)? {
        return Ok(());
    }
    for row in 0..columns.block.rows {
        stage.push(&columns.row(row))?;
        if stage.done() {
            break;
        }
    }
    Ok(())
}

/// The block being built.
enum Building {
    Columns(Builder),
    Rows(Rows),
}

#[derive(Clone, PartialEq)]
struct Shape {
    width: usize,
    names: Option<Arc<[String]>>,
    lined: bool,
}

impl Shape {
    /// Whether `record` has this shape, as `of()` would give it.
    fn fits(&self, record: &dyn Record) -> bool {
        let width = record.len();
        let names = match &self.names {
            None => !record.named(),
            Some(names) => {
                record.named()
                    && names.len() == width
                    && names
                        .iter()
                        .enumerate()
                        .all(|(position, name)| record.name(position).unwrap_or_default() == name.as_str())
            }
        };
        self.width == width && names && self.lined == record.line().is_some()
    }

    fn of(record: &dyn Record) -> Shape {
        let width = record.len();
        Shape {
            width,
            names: record.named().then(|| {
                (0..width)
                    .map(|position| record.name(position).unwrap_or_default().to_string())
                    .collect()
            }),
            lined: record.line().is_some(),
        }
    }
}

/// Builds a block of columns.
struct Builder {
    shape: Shape,
    rows: usize,
    columns: Vec<ColumnBuilder>,
    lines: Texts,
    labels: Labels,
    /// The bytes of the text pushed, each time it was.
    text: usize,
}

impl Builder {
    fn new(shape: Shape) -> Builder {
        Builder {
            columns: (0..shape.width).map(|_| ColumnBuilder::default()).collect(),
            shape,
            rows: 0,
            lines: Texts::default(),
            labels: Labels::default(),
            text: 0,
        }
    }

    /// About the bytes of the values pushed.
    fn bytes(&self) -> usize {
        let encoded = self.columns.iter().map(|column| match &column.encoding {
            Encoding::Encoded(bytes, _) => bytes.len(),
            _ => 8 * self.rows,
        });
        self.text + self.lines.bytes.len() + encoded.sum::<usize>()
    }

    fn push(&mut self, record: &dyn Record) {
        for (position, column) in self.columns.iter_mut().enumerate() {
            let value = record.get(position);
            if let Value::Str(text) | Value::Text(text) = &value {
                self.text += text.len();
            }
            column.push(value, self.rows, &mut self.labels);
        }
        if let Some(line) = record.line() {
            self.lines.push(line);
        }
        self.rows += 1;
    }

    fn finish(self) -> Built {
        let rows = self.rows;
        let mut columns: Vec<Column> = self.columns.into_iter().map(|column| column.finish(rows)).collect();
        if self.shape.lined {
            columns.push(Column::new(Values::Plain(self.lines, Typing::Typed), None));
        }
        Built {
            shape: self.shape,
            rows,
            columns,
            labels: self.labels,
        }
    }
}

/// A block of columns that has been built, before the cache takes its columns.
struct Built {
    shape: Shape,
    rows: usize,
    /// The columns, and after them the lines of the rows if they have them.
    columns: Vec<Column>,
    labels: Labels,
}

impl Built {
    /// The block, and its columns by position for the cache.
    fn store(self, cache: &'static Cache) -> (Arc<Stored>, Vec<(usize, Arc<Column>)>) {
        let stored = Arc::new(Stored {
            id: cache::number(),
            cache,
            known: self.columns[..self.shape.width].iter().map(known).collect(),
            kept: self.columns.iter().map(|column| spill::kept(&column.values)).collect(),
            shape: self.shape,
            rows: self.rows,
            labels: self.labels,
            path: OnceLock::new(),
            source: OnceLock::new(),
        });
        let columns = self.columns.into_iter().map(Arc::new).enumerate().collect();
        (stored, columns)
    }

    /// A view of the block that holds every column, for a block that is not kept.
    fn view(self, cache: &'static Cache) -> Columns {
        let (stored, columns) = self.store(cache);
        Columns {
            held: columns.into_iter().map(|(_, column)| OnceLock::from(column)).collect(),
            block: stored,
            opened: OnceLock::new(),
            failure: Mutex::new(None),
        }
    }
}

/// A block of columns as the cache knows it. Its columns are in the cache, or in its
/// file, or both. A column the cache does not hold is always in the file, as the cache
/// writes the block's file before it lets the first of its columns go. A block with a source
/// has its columns from that, and no file.
pub struct Stored {
    id: u64,
    cache: &'static Cache,
    shape: Shape,
    rows: usize,
    labels: Labels,
    /// What is known of each column, so that a stage can skip the block unread.
    known: Vec<Option<Known>>,
    /// How each column holds its values, which its file does not say.
    kept: Vec<spill::Kept>,
    /// The block's file, once it is written.
    path: OnceLock<std::path::PathBuf>,
    source: OnceLock<Source>,
}

impl Summary for Stored {
    fn column(&self, position: usize) -> Option<Known> {
        self.known.get(position)?.clone()
    }
}

impl Drop for Stored {
    fn drop(&mut self) {
        self.cache.forget(self.id, self.kept.len());
        if let Some(path) = self.path.get() {
            spill::remove(path);
        }
    }
}

/// Whether the values of a column are as their source typed them, or untyped text
/// held as what it reads as.
#[derive(Clone, Copy, PartialEq)]
enum Typing {
    Typed,
    Untyped,
}

/// Text held end to end.
#[derive(Default)]
struct Texts {
    bytes: String,
    ends: Vec<u32>,
}

impl Texts {
    fn push(&mut self, text: &str) {
        self.bytes.push_str(text);
        self.ends.push(self.bytes.len() as u32);
    }

    fn get(&self, place: usize) -> &str {
        let start = if place == 0 { 0 } else { self.ends[place - 1] as usize };
        &self.bytes[start..self.ends[place] as usize]
    }

    fn len(&self) -> usize {
        self.ends.len()
    }
}

/// The encodings a column takes while its block is built.
#[derive(Default)]
enum Encoding {
    /// Only nulls so far.
    #[default]
    Empty,
    Int(Vec<i64>, Typing),
    Float(Vec<f64>),
    Decimal(Vec<i64>, u8, Typing),
    Bool(Vec<bool>),
    /// Text, coded by a dictionary while it has few different values.
    Text {
        typing: Typing,
        words: Words,
        codes: Vec<u32>,
    },
    /// Text with many different values.
    Plain(Texts, Typing),
    /// Values of several kinds, or of a kind with no encoding of its own, each as
    /// `rows::encode()` writes it.
    Encoded(Vec<u8>, Vec<u32>),
}

/// The code of each different value of a column of text.
type Words = HashMap<String, u32, foldhash::fast::FixedState>;

/// The most different values a column of text is coded with. A block with more cannot
/// have few, as `few()` asks.
const MOST_WORDS: usize = BLOCK / 4;

/// Whether `words` different values are few among `values`, so that coding pays.
fn few(words: usize, values: usize) -> bool {
    words * 4 <= values
}

#[derive(Default)]
struct ColumnBuilder {
    encoding: Encoding,
    /// How many values the column holds, which is the rows that are not null.
    values: usize,
    /// The rows that are null, once one is.
    nulls: Option<Bits>,
}

/// What untyped text reads as, when it prints back as it was.
pub(crate) enum Read {
    Int(i64),
    Decimal(i64, u8),
}

/// What `text` reads as, if it is written as hawk prints a whole number, or a decimal
/// of at most 18 digits that a small decimal holds. Such text has no sign but a leading
/// `-`, no zero before another digit, and no `-` before a zero. `infer()` reads it as
/// that number, and the number prints back as the text.
pub(crate) fn read(text: &str) -> Option<Read> {
    let bytes = text.as_bytes();
    let (negative, digits) = match bytes.first()? {
        b'-' => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    let point = digits.iter().position(|byte| *byte == b'.');
    let (whole, fraction) = match point {
        Some(point) => (&digits[..point], &digits[point + 1..]),
        None => (digits, &digits[digits.len()..]),
    };
    let canonical = !whole.is_empty()
        && (whole[0] != b'0' || whole.len() == 1)
        && (point.is_none() || !fraction.is_empty())
        && whole.len() + fraction.len() <= 18
        && whole.iter().chain(fraction).all(u8::is_ascii_digit);
    if !canonical {
        return None;
    }
    let magnitude = whole
        .iter()
        .chain(fraction)
        .fold(0i64, |value, digit| value * 10 + i64::from(digit - b'0'));
    if negative && magnitude == 0 {
        return None;
    }
    let value = if negative { -magnitude } else { magnitude };
    match point {
        None => Some(Read::Int(value)),
        Some(_) => (magnitude <= MANTISSA).then_some(Read::Decimal(value, fraction.len() as u8)),
    }
}

impl ColumnBuilder {
    fn push(&mut self, value: Value<'_>, row: usize, labels: &mut Labels) {
        if value == Value::Null {
            self.nulls.get_or_insert_with(|| Bits::zeros(row)).push_run(true, 1);
            return;
        }
        if let Some(nulls) = &mut self.nulls {
            nulls.push_run(false, 1);
        }
        self.values += 1;
        if !self.add(&value, labels) {
            self.degrade(&value, labels);
            assert!(self.add(&value, labels), "a degraded encoding takes any value");
        }
    }

    /// Adds `value` in the current encoding, and gives whether it could.
    fn add(&mut self, value: &Value<'_>, labels: &mut Labels) -> bool {
        match (&mut self.encoding, value) {
            (Encoding::Empty, _) => {
                self.encoding = match value {
                    Value::Int(_) => Encoding::Int(Vec::new(), Typing::Typed),
                    Value::Float(_) => Encoding::Float(Vec::new()),
                    Value::Bool(_) => Encoding::Bool(Vec::new()),
                    Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => {
                        Encoding::Decimal(Vec::new(), small.scale(), Typing::Typed)
                    }
                    Value::Str(_) => text(Typing::Typed),
                    Value::Text(value) => match read(value) {
                        Some(Read::Int(_)) => Encoding::Int(Vec::new(), Typing::Untyped),
                        Some(Read::Decimal(_, scale)) => Encoding::Decimal(Vec::new(), scale, Typing::Untyped),
                        None => text(Typing::Untyped),
                    },
                    _ => Encoding::Encoded(Vec::new(), Vec::new()),
                };
                self.add(value, labels)
            }
            (Encoding::Int(values, Typing::Typed), Value::Int(value)) => {
                values.push(*value);
                true
            }
            (Encoding::Float(values), Value::Float(value)) => {
                values.push(*value);
                true
            }
            (Encoding::Bool(values), Value::Bool(value)) => {
                values.push(*value);
                true
            }
            (
                Encoding::Decimal(values, scale, Typing::Typed),
                Value::Scalar(Scalar::Decimal(Decimal::Small(small))),
            ) if *scale == small.scale() => {
                values.push(small.mantissa());
                true
            }
            (Encoding::Int(values, Typing::Untyped), Value::Text(text)) => match read(text) {
                Some(Read::Int(value)) => {
                    values.push(value);
                    true
                }
                _ => false,
            },
            (Encoding::Decimal(values, scale, Typing::Untyped), Value::Text(text)) => match read(text) {
                Some(Read::Decimal(mantissa, other)) if other == *scale => {
                    values.push(mantissa);
                    true
                }
                _ => false,
            },
            (Encoding::Text { typing, words, codes }, Value::Str(text) | Value::Text(text))
                if *typing == typing_of(value) =>
            {
                let code = match words.get(text.as_ref()) {
                    Some(code) => *code,
                    None => {
                        let code = words.len() as u32;
                        words.insert(text.to_string(), code);
                        code
                    }
                };
                codes.push(code);
                if words.len() > MOST_WORDS {
                    self.uncode();
                }
                true
            }
            (Encoding::Plain(texts, typing), Value::Str(text) | Value::Text(text)) if *typing == typing_of(value) => {
                texts.push(text);
                true
            }
            (Encoding::Encoded(bytes, ends), value) => {
                rows::encode(value, bytes, labels, None);
                ends.push(bytes.len() as u32);
                true
            }
            _ => false,
        }
    }

    /// Changes the encoding to one that takes `value` and every value held so far:
    /// untyped numbers to text when `value` is other untyped text, and anything else to
    /// `Encoded`.
    fn degrade(&mut self, value: &Value<'_>, labels: &mut Labels) {
        self.uncode();
        let held: Vec<Value<'static>> = (0..self.values - 1).map(|place| self.held(place)).collect();
        let untyped = |encoding: &Encoding| {
            matches!(
                encoding,
                Encoding::Int(_, Typing::Untyped) | Encoding::Decimal(_, _, Typing::Untyped)
            )
        };
        self.encoding = match untyped(&self.encoding) && matches!(value, Value::Text(_)) {
            true => text(Typing::Untyped),
            false => Encoding::Encoded(Vec::new(), Vec::new()),
        };
        for value in held {
            assert!(self.add(&value, labels), "the new encoding takes every value held");
        }
    }

    /// The value at `place` among those held, as it arrived.
    fn held(&self, place: usize) -> Value<'static> {
        match &self.encoding {
            Encoding::Empty => unreachable!("an empty column holds no value"),
            Encoding::Int(values, typing) => int(values[place], *typing),
            Encoding::Float(values) => Value::Float(values[place]),
            Encoding::Decimal(values, scale, typing) => decimal(values[place], *scale, *typing),
            Encoding::Bool(values) => Value::Bool(values[place]),
            Encoding::Text { .. } => unreachable!("degrade() uncodes text first"),
            Encoding::Plain(texts, typing) => typed(Cow::Owned(texts.get(place).to_string()), *typing),
            Encoding::Encoded(..) => unreachable!("an encoded column takes any value"),
        }
    }

    /// Holds coded text as plain text.
    fn uncode(&mut self) {
        if !matches!(self.encoding, Encoding::Text { .. }) {
            return;
        }
        let Encoding::Text { typing, words, codes } = std::mem::take(&mut self.encoding) else {
            unreachable!("matched above");
        };
        let mut ordered = vec![String::new(); words.len()];
        for (word, code) in words {
            ordered[code as usize] = word;
        }
        let mut texts = Texts::default();
        for code in codes {
            texts.push(&ordered[code as usize]);
        }
        self.encoding = Encoding::Plain(texts, typing);
    }

    fn finish(mut self, rows: usize) -> Column {
        if let Encoding::Text { words, .. } = &self.encoding {
            if !few(words.len(), self.values) {
                self.uncode();
            }
        }
        // Each buffer gives back what it grew by and did not use, as a block is kept.
        fn kept<T>(mut values: Vec<T>) -> Vec<T> {
            values.shrink_to_fit();
            values
        }
        let values = match self.encoding {
            Encoding::Empty => Values::Empty,
            Encoding::Int(values, typing) => Values::Int(kept(values), typing),
            Encoding::Float(values) => Values::Float(kept(values)),
            Encoding::Decimal(values, scale, typing) => Values::Decimal(kept(values), scale, typing),
            Encoding::Bool(values) => Values::Bool(kept(values)),
            Encoding::Text { typing, words, codes } => {
                let mut ordered = vec![String::new(); words.len()];
                for (word, code) in words {
                    ordered[code as usize] = word;
                }
                Values::Coded {
                    typing,
                    words: ordered,
                    codes: codes.iter().map(|code| *code as u16).collect(),
                }
            }
            Encoding::Plain(mut texts, typing) => {
                texts.bytes.shrink_to_fit();
                texts.ends.shrink_to_fit();
                Values::Plain(texts, typing)
            }
            Encoding::Encoded(bytes, ends) => Values::Encoded(kept(bytes), kept(ends)),
        };
        let nulls = self.nulls.map(|mut nulls| {
            nulls.push_run(false, rows - nulls.len());
            nulls
        });
        Column::new(values, nulls)
    }
}

fn text(typing: Typing) -> Encoding {
    Encoding::Text {
        typing,
        words: Words::default(),
        codes: Vec::new(),
    }
}

fn typing_of(value: &Value<'_>) -> Typing {
    match value {
        Value::Text(_) => Typing::Untyped,
        _ => Typing::Typed,
    }
}

fn typed(text: Cow<'_, str>, typing: Typing) -> Value<'_> {
    match typing {
        Typing::Typed => Value::Str(text),
        Typing::Untyped => Value::Text(text),
    }
}

fn int(value: i64, typing: Typing) -> Value<'static> {
    match typing {
        Typing::Typed => Value::Int(value),
        Typing::Untyped => Value::Text(Cow::Owned(value.to_string())),
    }
}

fn decimal(mantissa: i64, scale: u8, typing: Typing) -> Value<'static> {
    let decimal = Decimal::fit(mantissa.into(), scale.into());
    match typing {
        Typing::Typed => Value::Scalar(Scalar::Decimal(decimal)),
        Typing::Untyped => Value::Text(Cow::Owned(decimal.to_string())),
    }
}

/// The values of a column of a block, which are dense.
enum Values {
    Empty,
    Int(Vec<i64>, Typing),
    Float(Vec<f64>),
    Decimal(Vec<i64>, u8, Typing),
    Bool(Vec<bool>),
    /// Text by the code of each value among `words`, which are at most
    /// `MOST_WORDS`.
    Coded {
        typing: Typing,
        words: Vec<String>,
        codes: Vec<u16>,
    },
    Plain(Texts, Typing),
    Encoded(Vec<u8>, Vec<u32>),
}

struct Column {
    values: Values,
    /// The rows that are null, when the column has a null.
    nulls: Option<Bits>,
    /// The nulls before each word of `nulls`; see `place()`.
    ranks: Vec<u32>,
}

impl Column {
    fn new(values: Values, nulls: Option<Bits>) -> Column {
        let ranks = nulls.as_ref().map_or_else(Vec::new, |nulls| {
            let mut before = 0;
            nulls
                .words()
                .iter()
                .map(|word| {
                    let rank = before;
                    before += word.count_ones();
                    rank
                })
                .collect()
        });
        Column { values, nulls, ranks }
    }

    /// A column of `rows` nulls.
    fn nulls(rows: usize) -> Column {
        Column::new(Values::Empty, Some(Bits::ones(rows)))
    }

    /// The place of the value of `row` among `values`, or `None` for a null. It is
    /// the row less the nulls before it.
    fn place(&self, row: usize) -> Option<usize> {
        let Some(nulls) = &self.nulls else {
            return Some(row);
        };
        if nulls.get(row) {
            return None;
        }
        let before = nulls.words()[row / 64] & ((1u64 << (row % 64)) - 1);
        Some(row - self.ranks[row / 64] as usize - before.count_ones() as usize)
    }
}

/// A view of a block for a replay. It fetches each column from the cache, or from the
/// block's file, when it is first asked for, and keeps it until the view is dropped,
/// so that the cache can let it go while the view still reads it.
pub struct Columns {
    block: Arc<Stored>,
    held: Vec<OnceLock<Arc<Column>>>,
    opened: OnceLock<Option<spill::Opened>>,
    /// The first failure to read a column from the file. The column then reads as
    /// nulls, and `replay()` gives the failure once the block is done.
    failure: Mutex<Option<anyhow::Error>>,
}

/// About the bytes `column` takes in memory.
fn bytes(column: &Column) -> usize {
    fn of<T>(values: &Vec<T>) -> usize {
        values.capacity() * std::mem::size_of::<T>()
    }
    let values = match &column.values {
        Values::Empty => 0,
        Values::Int(values, _) | Values::Decimal(values, _, _) => of(values),
        Values::Float(values) => of(values),
        Values::Bool(values) => of(values),
        Values::Coded { words, codes, .. } => of(codes) + words.iter().map(|word| word.capacity() + 24).sum::<usize>(),
        Values::Plain(texts, _) => texts.bytes.capacity() + of(&texts.ends),
        Values::Encoded(bytes, ends) => of(bytes) + of(ends),
    };
    values + of(&column.ranks) + column.nulls.as_ref().map_or(0, |nulls| nulls.words().len() * 8)
}

impl Columns {
    fn of(block: &Arc<Stored>) -> Columns {
        Columns {
            block: block.clone(),
            held: block.kept.iter().map(|_| OnceLock::new()).collect(),
            opened: OnceLock::new(),
            failure: Mutex::new(None),
        }
    }

    /// Keeps the first failure to read a column.
    fn fail(&self, error: anyhow::Error) {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert(error);
    }

    /// The first failure to read a column, which `replay()` gives once the block is done.
    fn failure(&self) -> Option<anyhow::Error> {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// The column at `position`, fetched on first use.
    fn held(&self, position: usize) -> Option<&Column> {
        let cell = self.held.get(position)?;
        Some(cell.get_or_init(|| self.fetch(position)))
    }

    fn fetch(&self, position: usize) -> Arc<Column> {
        if let Some(column) = self.block.cache.get(self.block.id, position) {
            return column;
        }
        let fail = |error: anyhow::Error| {
            self.fail(error);
            Arc::new(Column::nulls(self.block.rows))
        };
        if let Some(source) = self.block.source.get() {
            let read =
                source(position).and_then(|bytes| packed::read_column(&bytes, self.block.rows, &self.block.labels));
            let column = match read {
                Ok(column) => Arc::new(column),
                Err(error) => return fail(error),
            };
            if let Err(error) = self.block.cache.insert(&self.block, vec![(position, column.clone())]) {
                self.fail(error);
            }
            return column;
        }
        let opened = self.opened.get_or_init(|| {
            let path = self
                .block
                .path
                .get()
                .cloned()
                .expect("a column the cache lets go is in the file");
            match spill::Opened::open(path, self.block.kept.clone(), self.block.rows) {
                Ok(opened) => Some(opened),
                Err(error) => {
                    self.fail(error);
                    None
                }
            }
        });
        let Some(opened) = opened else {
            return Arc::new(Column::nulls(self.block.rows));
        };
        match opened.column(position) {
            Ok(column) => {
                let column = Arc::new(column);
                if let Err(error) = self.block.cache.insert(&self.block, vec![(position, column.clone())]) {
                    self.fail(error);
                }
                column
            }
            Err(error) => fail(error),
        }
    }

    /// The line of each row, when rows have one.
    fn lines(&self) -> Option<&Texts> {
        if !self.block.shape.lined {
            return None;
        }
        match &self.held(self.block.shape.width)?.values {
            Values::Plain(texts, _) => Some(texts),
            _ => None,
        }
    }

    fn row(&self, row: usize) -> RowOf<'_> {
        RowOf { block: self, row }
    }

    fn get(&self, position: usize, row: usize) -> Value<'_> {
        if position >= self.block.shape.width {
            return Value::Null;
        }
        let Some(column) = self.held(position) else {
            return Value::Null;
        };
        let Some(place) = column.place(row) else {
            return Value::Null;
        };
        match &column.values {
            Values::Empty => Value::Null,
            Values::Int(values, typing) => int(values[place], *typing),
            Values::Float(values) => Value::Float(values[place]),
            Values::Decimal(values, scale, typing) => decimal(values[place], *scale, *typing),
            Values::Bool(values) => Value::Bool(values[place]),
            Values::Coded { typing, words, codes } => typed(Cow::Borrowed(&words[codes[place] as usize]), *typing),
            Values::Plain(texts, typing) => typed(Cow::Borrowed(texts.get(place)), *typing),
            Values::Encoded(bytes, ends) => {
                let start = if place == 0 { 0 } else { ends[place - 1] as usize };
                let mut input = &bytes[start..ends[place] as usize];
                rows::decode(&mut input, &self.block.labels, "")
            }
        }
    }
}

/// A row of a block of columns.
struct RowOf<'a> {
    block: &'a Columns,
    row: usize,
}

impl Record for RowOf<'_> {
    fn len(&self) -> usize {
        self.block.block.shape.width
    }

    fn get(&self, position: usize) -> Value<'_> {
        self.block.get(position, self.row)
    }

    fn named(&self) -> bool {
        self.block.block.shape.names.is_some()
    }

    fn name(&self, position: usize) -> Option<&str> {
        self.block.block.shape.names.as_ref()?.get(position).map(String::as_str)
    }

    fn field(&self, name: &str) -> Option<Value<'_>> {
        let position = self
            .block
            .block
            .shape
            .names
            .as_ref()?
            .iter()
            .position(|field| field == name)?;
        Some(self.get(position))
    }

    fn line(&self) -> Option<&str> {
        self.block.lines().map(|lines| lines.get(self.row))
    }
}

impl Batch for Columns {
    fn rows(&self) -> usize {
        self.block.rows
    }

    fn column(&self, position: usize) -> Result<Slice<'_>> {
        let Some(column) = self.held(position) else {
            return Ok(Slice::Int64(Cow::Owned(Vec::new())));
        };
        Ok(match &column.values {
            Values::Empty => Slice::Int64(Cow::Owned(Vec::new())),
            Values::Int(values, _) => Slice::Int64(Cow::Borrowed(values)),
            Values::Float(values) => Slice::Double(Cow::Borrowed(values)),
            Values::Decimal(values, scale, _) => Slice::Decimal64(Cow::Borrowed(values), i64::from(*scale)),
            _ => Slice::Other(Box::new(move |row| self.get(position, row).infer())),
        })
    }

    fn value(&self, position: usize, row: usize) -> Value<'_> {
        self.get(position, row)
    }

    fn is_null(&self, position: usize, row: usize) -> bool {
        match self.held(position) {
            Some(column) => column.nulls.as_ref().is_some_and(|nulls| nulls.get(row)),
            None => true,
        }
    }

    fn nulls(&self, position: usize) -> Option<Bits> {
        self.held(position)?.nulls.clone()
    }

    fn push(&self, row: usize, stage: &mut dyn Stage) -> Result<()> {
        stage.push(&self.row(row))
    }

    fn visit(&self, row: usize, f: &mut dyn FnMut(&dyn Record) -> Result<()>) -> Result<()> {
        f(&self.row(row))
    }

    /// Typed text, and untyped text whose every value reads as the text it is, so that
    /// a code stands for one value however it is read.
    fn codes(&self, position: usize) -> Option<Coded<'_>> {
        let column = self.held(position)?;
        let Values::Coded { typing, words, codes } = &column.values else {
            return None;
        };
        let untyped = *typing == Typing::Untyped;
        if untyped
            && !words
                .iter()
                .all(|word| Value::Text(Cow::Borrowed(word)).infer() == Value::Str(Cow::Borrowed(word)))
        {
            return None;
        }
        let codes = match &column.nulls {
            None => codes.iter().map(|code| u32::from(*code)).collect(),
            Some(_) => (0..self.block.rows)
                .map(|row| column.place(row).map_or(NULL_CODE, |place| u32::from(codes[place])))
                .collect(),
        };
        Some(Coded {
            codes,
            words: words.iter().map(String::as_str).collect(),
            untyped,
        })
    }
}

/// What is known of `column`: bounds of numbers and of typed text. Untyped text has
/// none, as what it reads as is not ordered as its text is.
fn known(column: &Column) -> Option<Known> {
    {
        let nulls = column.nulls.is_some();
        let bounds = match &column.values {
            Values::Empty => None,
            Values::Int(values, _) => {
                let (least, most) = crate::simd::range(values)?;
                Some(Bounds::Int(least, most))
            }
            Values::Decimal(values, scale, _) => {
                let (least, most) = crate::simd::range(values)?;
                Some(Bounds::Decimal(i128::from(least), i128::from(most), i64::from(*scale)))
            }
            Values::Float(values) => {
                if values.iter().any(|value| value.is_nan()) {
                    return None;
                }
                let least = values.iter().copied().fold(f64::INFINITY, f64::min);
                let most = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                Some(Bounds::Float(least, most))
            }
            Values::Coded {
                typing: Typing::Typed,
                words,
                ..
            } => {
                let least = words.iter().min()?;
                let most = words.iter().max()?;
                Some(Bounds::Text(least.as_bytes().to_vec(), most.as_bytes().to_vec()))
            }
            Values::Plain(texts, Typing::Typed) => {
                let least = (0..texts.len()).map(|place| texts.get(place)).min()?;
                let most = (0..texts.len()).map(|place| texts.get(place)).max()?;
                Some(Bounds::Text(least.as_bytes().to_vec(), most.as_bytes().to_vec()))
            }
            _ => return None,
        };
        Some(Known { bounds, nulls })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(blocks: &Blocks) -> Vec<Vec<Value<'static>>> {
        fn values(row: &dyn Record) -> Vec<Value<'static>> {
            (0..row.len()).map(|position| row.get(position).owned()).collect()
        }
        let mut out = Vec::new();
        for block in blocks.blocks() {
            match block {
                Block::Columns(stored) => {
                    let held = Columns::of(stored);
                    out.extend((0..stored.rows).map(|row| values(&held.row(row))));
                    assert!(held.failure().is_none());
                }
                Block::Rows(held) => out.extend(held.iter().map(|row| values(&row))),
            }
        }
        out
    }

    fn text(value: &str) -> Value<'static> {
        Value::Text(Cow::Owned(value.to_string()))
    }

    fn input() -> Vec<Vec<Value<'static>>> {
        vec![
            vec![
                text("7"),
                text("1.50"),
                Value::Int(1),
                text("a"),
                Value::Str("x".into()),
            ],
            vec![text("007"), text("2.25"), Value::Null, text("b"), Value::Float(1.5)],
            vec![Value::Null, text("-3.00"), Value::Int(-4), Value::Null, Value::Null],
            vec![text("+8"), text("1e3"), Value::Int(9), text("a"), Value::Bool(true)],
        ]
    }

    /// Each value reads back as it arrived, whatever the encoding its column took.
    #[test]
    fn values_read_back_as_they_arrived() {
        let mut blocks = Blocks::default();
        for row in &input() {
            blocks.push(row).unwrap();
        }
        blocks.finish().unwrap();
        assert_eq!(rows(&blocks), input());
    }

    /// Columns past the budget are let go once their block is written to a file. The
    /// block reads back as it was, its columns come back to the cache as they are read,
    /// and its file goes when the block does.
    #[test]
    fn evicted_columns_read_back_as_they_were() {
        let directory = std::env::temp_dir().join(format!("hawk-test-spill-{}", std::process::id()));
        let cache: &'static Cache = Box::leak(Box::new(Cache::new(0)));
        cache.set_directory(directory.clone());
        let mut blocks = Blocks {
            cache,
            ..Blocks::default()
        };
        for row in &input() {
            blocks.push(row).unwrap();
        }
        blocks.finish().unwrap();
        let Block::Columns(stored) = &blocks.blocks()[0] else {
            panic!("expected columns");
        };
        assert!(stored.path.get().is_some());
        assert!(!cache.holds(stored.id, 0));
        assert_eq!(rows(&blocks), input());
        cache.set_budget(usize::MAX);
        assert_eq!(rows(&blocks), input());
        assert!(cache.holds(stored.id, 0));
        drop(blocks);
        assert!(!directory.join(format!("hawk-{}", std::process::id())).exists());
        std::fs::remove_dir(&directory).unwrap();
    }

    /// Untyped text that prints back as it was is held as numbers, and its column reads
    /// as numbers, while its values read as the text they were.
    #[test]
    fn untyped_numbers_are_held_as_numbers() {
        let mut blocks = Blocks::default();
        for row in [[text("10"), text("1.50")], [text("-2"), text("0.25")]] {
            blocks.push(&row.to_vec()).unwrap();
        }
        blocks.finish().unwrap();
        let Block::Columns(stored) = &blocks.blocks()[0] else {
            panic!("expected columns");
        };
        let columns = &Columns::of(stored);
        assert!(matches!(Batch::column(columns, 0).unwrap(), Slice::Int64(values) if values[..] == [10, -2]));
        assert!(matches!(Batch::column(columns, 1).unwrap(), Slice::Decimal64(values, 2) if values[..] == [150, 25]));
        assert_eq!(columns.get(1, 1), text("0.25"));
        assert_eq!(
            Summary::column(&**stored, 0),
            Some(Known {
                bounds: Some(Bounds::Int(-2, 10)),
                nulls: false
            })
        );
    }

    /// `read()` gives what `infer()` gives, for text that prints back as it was.
    #[test]
    fn read_agrees_with_infer() {
        let cases = [
            "0",
            "7",
            "-7",
            "10",
            "007",
            "+7",
            "-0",
            "0.5",
            "-0.5",
            "0.50",
            "577.10",
            "-0.00",
            "00.5",
            ".5",
            "5.",
            "1e3",
            "1.5e3",
            "123456789012345678",
            "1234567890123456789",
            "12345678901234567.8",
            "1-2",
            "--1",
            "-",
            "",
            "1.2.3",
            "9223372036854775807",
            "abc",
        ];
        for case in cases {
            let inferred = Value::Text(Cow::Borrowed(case)).infer();
            let expected = match &inferred {
                Value::Int(value) if value.to_string() == case => Some(inferred.clone()),
                Value::Scalar(Scalar::Decimal(decimal @ Decimal::Small(..))) if decimal.to_string() == case => {
                    Some(inferred.clone())
                }
                _ => None,
            };
            let read = read(case).map(|read| match read {
                Read::Int(value) => Value::Int(value),
                Read::Decimal(mantissa, scale) => {
                    Value::Scalar(Scalar::Decimal(Decimal::fit(mantissa.into(), scale.into())))
                }
            });
            let fits = |value: &Option<Value<'_>>| value.as_ref().map(Value::text).map(|text| text.into_owned());
            // Text of 19 digits is held as text, which keeps it exact, though `infer()`
            // reads it as a number.
            if case.trim_start_matches('-').len() < 19 {
                assert_eq!(fits(&read), fits(&expected), "{case}");
            } else {
                assert_eq!(read, None, "{case}");
            }
        }
    }

    /// A row of another shape ends a large block, and turns a small one into rows.
    #[test]
    fn shapes_divide_blocks() {
        let mut blocks = Blocks::default();
        for number in 0..SMALL as i64 {
            blocks.push(&vec![Value::Int(number)]).unwrap();
        }
        blocks.push(&vec![Value::Int(1), Value::Int(2)]).unwrap();
        blocks.push(&vec![Value::Int(3)]).unwrap();
        blocks.finish().unwrap();
        let kinds: Vec<bool> = blocks
            .blocks()
            .iter()
            .map(|block| matches!(block, Block::Columns(_)))
            .collect();
        assert_eq!(kinds, [true, false]);
        assert_eq!(rows(&blocks).len(), SMALL + 2);
    }
}

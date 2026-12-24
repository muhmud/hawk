//! `stream:live()`: a stream whose output is kept up to date as rows arrive. The input
//! is read to its end, and then the rows added to it are taken in as they come, until
//! Ctrl-C. On a terminal the output is a table that is drawn again as it changes, with
//! what changed lit up for a moment. Elsewhere it is the changes themselves.
//!
//! Glossary:
//!   followed  a file input of a live stream, which is read past its end as it grows;
//!             see `Follow`
//!   idle      of the input, that it has no more rows for now. The groups that changed
//!             since it was last idle are passed on then, so that a burst of rows, such
//!             as the whole file at the start, changes the output once; see `idle()`
//!   key       of a row of the output, the place of its group in `Group`, so that a
//!             group's new row replaces its old one. A stream without a `select` of
//!             aggregates has no keys, and each row is a new one
//!   change    a row of the output as it is written where it is not drawn: a group's
//!             old row with `sign` -1 and its new one with `sign` 1, or a row of a
//!             stream without keys as it is
//!   board     the rows a terminal shows, which a thread draws; see `Board`
//!   mark      `▲` or `▼` beside a row of the board that moved up or down because its
//!             own values changed, which fades as its lit values do; see `Moves`
//!
//! NOTE: a live stream reads one input. The steps it runs are those that look at one
//! row at a time, a `select` of aggregates, `sort` and `head`; see `Session::live()`.

use std::cell::{Cell as Flag, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

use crate::grid::{self, Cell, Style};
use crate::group::{Accumulator, GroupColumn, GroupExpr, Keys, Kind};
use crate::matching::expand;
use crate::record::{Layout, Record, Row};
use crate::sort::{Direction, SortKey};
use crate::stage::{Reader, Stage};
use crate::value::Value;

/// Whether Ctrl-C has ended the live stream, after which a followed file ends where it is.
static STOPPED: AtomicBool = AtomicBool::new(false);

type Idle = Box<dyn FnMut() -> Result<()>>;

thread_local! {
    /// Whether file inputs opened now are followed, as they are while a live stream runs.
    static FOLLOWING: Flag<bool> = const { Flag::new(false) };
    /// Whether a followed file is read from its end, for `live { from = "end" }`.
    static FROM_END: Flag<bool> = const { Flag::new(false) };
    /// What runs when the input is idle, which `Group` sets.
    static IDLE: RefCell<Option<Idle>> = RefCell::new(None);
}

/// How long a followed file waits before it looks for more, and the board between draws.
const PAUSE: Duration = Duration::from_millis(100);

/// How long a changed value stays lit on the board.
const LIT: Duration = Duration::from_millis(1000);

/// The most rows the board keeps of a stream without keys and without a `sort`, of which
/// it shows the last.
const KEPT: usize = 10_000;

/// Whether inputs opened now are followed.
pub fn following() -> bool {
    FOLLOWING.with(Flag::get)
}

/// Makes the inputs opened while `run` runs followed, from their end if `from_end`.
pub fn follow<T>(from_end: bool, run: impl FnOnce() -> Result<T>) -> Result<T> {
    STOPPED.store(false, Ordering::SeqCst);
    FROM_END.with(|flag| flag.set(from_end));
    crate::listen::arriving();
    crate::interrupt::on_interrupt(Box::new(|| STOPPED.store(true, Ordering::SeqCst)));
    FOLLOWING.with(|following| following.set(true));
    let ran = run();
    FOLLOWING.with(|following| following.set(false));
    IDLE.with(|idle| idle.borrow_mut().take());
    ran
}

/// Tells the live stream that its input is idle, for an input to call before it waits.
/// It does nothing outside a live stream.
///
/// NOTE: the input must be read on the thread that runs the stages, and every row it
/// has handed out must have been pushed.
pub fn idle() -> io::Result<()> {
    let Some(mut idle) = IDLE.with(|idle| idle.borrow_mut().take()) else {
        return Ok(());
    };
    let ran = idle();
    IDLE.with(|slot| *slot.borrow_mut() = Some(idle));
    ran.map_err(io::Error::other)
}

fn stopped() -> bool {
    // The full-screen REPL stops an entry by `crate::io::cancel()`.
    STOPPED.load(Ordering::SeqCst) || crate::io::cancelled()
}

/// A followed file: at its end it waits for more, and it ends only at Ctrl-C.
///
/// From its end, it gives first its header line, if `header` says it has one, and then
/// what is added after it was opened. A line that was being written then is left out,
/// e.g. of `a 1\nb 2\nc` the rows read start after the `c` line.
pub struct Follow {
    file: File,
    /// The header line still to give.
    header: io::Cursor<Vec<u8>>,
    /// Whether what is read up to the next line break is the end of a line left out.
    partial: bool,
}

impl Follow {
    pub fn open(path: &Path, header: bool) -> io::Result<Follow> {
        let mut file = File::open(path)?;
        let mut line = Vec::new();
        let mut partial = false;
        if FROM_END.with(Flag::get) {
            if header {
                io::BufRead::read_until(&mut io::BufReader::new(&mut file), b'\n', &mut line)?;
            }
            let end = file.seek(SeekFrom::End(0))?;
            if end > line.len() as u64 {
                let mut last = [0];
                file.seek(SeekFrom::End(-1))?;
                file.read_exact(&mut last)?;
                partial = last[0] != b'\n';
            }
        }
        Ok(Follow {
            file,
            header: io::Cursor::new(line),
            partial,
        })
    }
}

impl Read for Follow {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.header.read(buffer)?;
        if count > 0 {
            return Ok(count);
        }
        let mut told = false;
        loop {
            let mut count = self.file.read(buffer)?;
            if self.partial && count > 0 {
                match memchr::memchr(b'\n', &buffer[..count]) {
                    Some(end) => {
                        self.partial = false;
                        buffer.copy_within(end + 1..count, 0);
                        count -= end + 1;
                    }
                    None => count = 0,
                }
                if count == 0 {
                    continue;
                }
            }
            if count > 0 || stopped() {
                return Ok(count);
            }
            if !told {
                idle()?;
                told = true;
            }
            std::thread::sleep(PAUSE);
        }
    }
}

/// Standard input in a live stream, which a thread reads, so that it can say when the
/// input is idle.
pub struct Arriving {
    received: Receiver<io::Result<Vec<u8>>>,
    chunk: Vec<u8>,
    taken: usize,
}

impl Arriving {
    pub fn stdin() -> Arriving {
        let (send, received) = mpsc::channel();
        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            loop {
                let mut chunk = vec![0; 64 * 1024];
                let read = stdin.read(&mut chunk).map(|count| {
                    chunk.truncate(count);
                    chunk
                });
                let end = !matches!(&read, Ok(chunk) if !chunk.is_empty());
                if send.send(read).is_err() || end {
                    return;
                }
            }
        });
        Arriving {
            received,
            chunk: Vec::new(),
            taken: 0,
        }
    }
}

impl Read for Arriving {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.taken == self.chunk.len() {
            let read = match self.received.try_recv() {
                Ok(read) => read,
                Err(TryRecvError::Empty) => {
                    idle()?;
                    self.received.recv().unwrap_or(Ok(Vec::new()))
                }
                Err(TryRecvError::Disconnected) => Ok(Vec::new()),
            };
            (self.chunk, self.taken) = (read?, 0);
        }
        let count = buffer.len().min(self.chunk.len() - self.taken);
        buffer[..count].copy_from_slice(&self.chunk[self.taken..self.taken + count]);
        self.taken += count;
        Ok(count)
    }
}

/// What the steps of a live stream pass to its sink beside a row: its key and its sort
/// values, and whether the sink took the row, so that `Group` can tell that a filter
/// after it dropped a group.
#[derive(Default)]
struct Current {
    key: Option<usize>,
    order: Option<Vec<Value<'static>>>,
    received: bool,
}

/// What the stages of one live stream share.
#[derive(Clone)]
pub struct Shared {
    current: Rc<RefCell<Current>>,
    output: Rc<RefCell<Option<Output>>>,
    directions: Rc<RefCell<Vec<Direction>>>,
    limit: Rc<Flag<Option<u64>>>,
}

impl Shared {
    /// `board` says whether the output is drawn on the terminal, and otherwise `changes`
    /// is the sink its changes are written to.
    pub fn new(board: bool, changes: Option<Box<dyn Stage>>) -> Shared {
        let output = match (board, changes) {
            (true, _) | (false, None) => Output::Board(Painter::new()),
            (false, Some(next)) => Output::Changes {
                next,
                columns: Vec::new(),
                keyed: None,
                rows: HashMap::new(),
            },
        };
        Shared {
            current: Rc::default(),
            output: Rc::new(RefCell::new(Some(output))),
            directions: Rc::default(),
            limit: Rc::default(),
        }
    }

    fn with_output<T>(&self, act: impl FnOnce(&mut Output) -> Result<T>) -> Result<T> {
        let mut output = self.output.borrow_mut();
        act(output
            .as_mut()
            .expect("the output of a live stream is there until it finishes"))
    }
}

/// A `select` of aggregates in a live stream: it keeps a group for each key as
/// `crate::group::Group` does, and when the input is idle it passes on the row of each
/// group that changed.
pub struct Group {
    columns: Vec<GroupColumn>,
    readers: Vec<Column>,
    layout: Layout,
    /// Shared with the hook that `idle()` runs.
    groups: Rc<RefCell<Groups>>,
}

enum Column {
    Key(Reader),
    Aggregate(Kind, Option<Reader>),
}

struct Groups {
    /// Which aggregate each column is, or `None` for a key.
    kinds: Vec<Option<Kind>>,
    keys: Keys,
    groups: Vec<(Vec<Value<'static>>, Vec<Accumulator>)>,
    /// The groups changed since rows were last passed on, and which they are.
    changed: Vec<usize>,
    marked: Vec<bool>,
    shared: Shared,
    next: Box<dyn Stage>,
}

impl Groups {
    fn place(&mut self, keys: &[Value<'_>]) -> usize {
        let (number, new) = self.keys.number(keys);
        if new {
            let accumulators = self
                .kinds
                .iter()
                .flatten()
                .map(|kind| Accumulator::new(kind.clone()))
                .collect();
            self.groups
                .push((keys.iter().map(Value::owned).collect(), accumulators));
            self.marked.push(false);
        }
        number
    }

    fn mark(&mut self, place: usize) {
        if !self.marked[place] {
            self.marked[place] = true;
            self.changed.push(place);
        }
    }

    /// Passes on the row of each changed group.
    fn pass(&mut self) -> Result<()> {
        for place in std::mem::take(&mut self.changed) {
            self.marked[place] = false;
            let (keys, accumulators) = &self.groups[place];
            let (mut keys, mut accumulators) = (keys.iter(), accumulators.iter());
            let values: Vec<Value<'_>> = self
                .kinds
                .iter()
                .filter_map(|kind| match kind {
                    None => keys.next().map(Value::borrowed),
                    Some(_) => accumulators.next().map(Accumulator::value),
                })
                .collect();
            *self.shared.current.borrow_mut() = Current {
                key: Some(place),
                ..Current::default()
            };
            self.next.push(&values)?;
            let received = std::mem::take(&mut *self.shared.current.borrow_mut()).received;
            if !received {
                self.shared.with_output(|output| output.remove(place))?;
            }
        }
        Ok(())
    }
}

impl Group {
    pub fn new(columns: Vec<GroupColumn>, shared: Shared, next: Box<dyn Stage>) -> Group {
        Group {
            columns,
            readers: Vec::new(),
            layout: Layout::unknown(),
            groups: Rc::new(RefCell::new(Groups {
                kinds: Vec::new(),
                keys: Keys::default(),
                groups: Vec::new(),
                changed: Vec::new(),
                marked: Vec::new(),
                shared,
                next,
            })),
        }
    }
}

impl Stage for Group {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let mut names = Vec::new();
        for column in expand(std::mem::take(&mut self.columns), layout, "select")? {
            let (reader, inherited) = match column.expr {
                GroupExpr::Key(expr) => {
                    let (reader, name) = Reader::new(expr, layout)?;
                    (Column::Key(reader), name)
                }
                GroupExpr::Aggregate(kind, None) => (Column::Aggregate(kind, None), None),
                GroupExpr::Aggregate(kind, Some(expr)) => {
                    (Column::Aggregate(kind, Some(Reader::new(expr, layout)?.0)), None)
                }
            };
            names.push(column.name.or(inherited));
            self.readers.push(reader);
        }
        self.layout = layout.clone();
        let mut groups = self.groups.borrow_mut();
        groups.kinds = self
            .readers
            .iter()
            .map(|column| match column {
                Column::Key(_) => None,
                Column::Aggregate(kind, _) => Some(kind.clone()),
            })
            .collect();
        groups.next.start(&Layout::new(names))?;
        // Without keys there is one group, which has a row before any row comes.
        if groups.kinds.iter().all(Option::is_some) {
            let place = groups.place(&[]);
            groups.mark(place);
        }
        let shared = self.groups.clone();
        IDLE.with(|idle| *idle.borrow_mut() = Some(Box::new(move || shared.borrow_mut().pass())));
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut keys = Vec::new();
        let mut values = Vec::new();
        for column in &mut self.readers {
            match column {
                Column::Key(reader) => keys.push(reader.read(row)?),
                Column::Aggregate(_, None) => values.push(None),
                Column::Aggregate(_, Some(reader)) => values.push(Some(reader.read(row)?)),
            }
        }
        let mut groups = self.groups.borrow_mut();
        let place = groups.place(&keys);
        for (accumulator, value) in groups.groups[place].1.iter_mut().zip(values) {
            accumulator.step(value)?;
        }
        groups.mark(place);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let mut groups = self.groups.borrow_mut();
        groups.pass()?;
        groups.next.finish()
    }
}

/// A `sort` in a live stream: it passes rows on as they come, with their sort values for
/// the board, which keeps its rows in that order.
pub struct Ordered {
    keys: Vec<SortKey>,
    readers: Vec<Reader>,
    layout: Layout,
    shared: Shared,
    next: Box<dyn Stage>,
}

impl Ordered {
    pub fn new(keys: Vec<SortKey>, shared: Shared, next: Box<dyn Stage>) -> Ordered {
        Ordered {
            keys,
            readers: Vec::new(),
            layout: Layout::unknown(),
            shared,
            next,
        }
    }
}

impl Stage for Ordered {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        let mut directions = Vec::new();
        for key in expand(std::mem::take(&mut self.keys), layout, "sort")? {
            self.readers.push(Reader::new(key.expr, layout)?.0);
            directions.push(key.direction);
        }
        *self.shared.directions.borrow_mut() = directions;
        self.layout = layout.clone();
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut values = Vec::with_capacity(self.readers.len());
        for reader in &mut self.readers {
            values.push(reader.read(row)?.infer().owned());
        }
        self.shared.current.borrow_mut().order = Some(values);
        self.next.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }
}

/// A `head` in a live stream: it passes every row on, and the board shows the first
/// `count` of its rows.
pub struct Limit {
    count: u64,
    shared: Shared,
    next: Box<dyn Stage>,
}

impl Limit {
    pub fn new(count: u64, shared: Shared, next: Box<dyn Stage>) -> Limit {
        Limit { count, shared, next }
    }
}

impl Stage for Limit {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.shared.limit.set(Some(self.count));
        self.next.start(layout)
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        self.next.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.next.finish()
    }
}

/// The end of a live stream, which gives its rows to the board or writes its changes.
pub struct Sink {
    shared: Shared,
    layout: Layout,
    /// The names of the columns, where `None` is a column that has none, as of text.
    columns: Vec<Option<String>>,
}

impl Sink {
    pub fn new(shared: Shared) -> Sink {
        Sink {
            shared,
            layout: Layout::unknown(),
            columns: Vec::new(),
        }
    }
}

impl Stage for Sink {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.layout = layout.clone();
        self.columns = layout.columns().map(|columns| columns.to_vec()).unwrap_or_default();
        let (columns, directions, limit) = (
            self.columns.clone(),
            self.shared.directions.borrow().clone(),
            self.shared.limit.get(),
        );
        self.shared
            .with_output(|output| output.start(columns, directions, limit))
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut values = vec![Value::Null; self.columns.len()];
        for position in 0..record.len() {
            let name = row.name(position).map(str::to_string);
            let known = match &name {
                Some(name) => self.columns.iter().position(|known| known.as_ref() == Some(name)),
                None => (position < self.columns.len()).then_some(position),
            };
            let place = match known {
                Some(place) => place,
                None => {
                    self.columns.push(name);
                    values.push(Value::Null);
                    self.columns.len() - 1
                }
            };
            values[place] = record.get(position).owned();
        }
        let (key, order) = {
            let mut current = self.shared.current.borrow_mut();
            current.received = true;
            (current.key, current.order.take())
        };
        let columns = self.columns.clone();
        self.shared
            .with_output(|output| output.put(&columns, key, order, values))
    }

    fn finish(&mut self) -> Result<()> {
        match self.shared.output.borrow_mut().take() {
            Some(output) => output.finish(),
            None => Ok(()),
        }
    }
}

/// Where a live stream's rows go: to the board, or as changes to a sink.
enum Output {
    Board(Painter),
    Changes {
        next: Box<dyn Stage>,
        columns: Vec<Option<String>>,
        /// Whether the rows have keys, once the first has come.
        keyed: Option<bool>,
        /// The row last written for each key.
        rows: HashMap<usize, Vec<Value<'static>>>,
    },
}

impl Output {
    fn start(&mut self, columns: Vec<Option<String>>, directions: Vec<Direction>, limit: Option<u64>) -> Result<()> {
        match self {
            Output::Board(painter) => painter.start(columns, directions, limit),
            Output::Changes { columns: held, .. } => {
                *held = columns;
                Ok(())
            }
        }
    }

    fn put(
        &mut self,
        names: &[Option<String>],
        key: Option<usize>,
        order: Option<Vec<Value<'static>>>,
        values: Vec<Value<'static>>,
    ) -> Result<()> {
        match self {
            Output::Board(painter) => {
                painter.put(names, key, order, values);
                Ok(())
            }
            Output::Changes { next, keyed, rows, .. } => {
                if keyed.is_none() {
                    *keyed = Some(key.is_some());
                    // The rows of a stream whose records name their own fields, such as
                    // JSON, give the names the layout did not.
                    let mut names = names.to_vec();
                    if key.is_some() {
                        names.push(Some("sign".to_string()));
                    }
                    next.start(&Layout::new(names))?;
                }
                match key {
                    None => next.push(&values)?,
                    Some(key) => {
                        if let Some(mut old) = rows.remove(&key) {
                            old.push(Value::Int(-1));
                            next.push(&old)?;
                        }
                        let mut new = values.clone();
                        new.push(Value::Int(1));
                        next.push(&new)?;
                        rows.insert(key, values);
                    }
                }
                next.flush()
            }
        }
    }

    fn remove(&mut self, key: usize) -> Result<()> {
        match self {
            Output::Board(painter) => {
                painter.remove(key);
                Ok(())
            }
            Output::Changes { next, rows, .. } => {
                if let Some(mut old) = rows.remove(&key) {
                    old.push(Value::Int(-1));
                    next.push(&old)?;
                    next.flush()?;
                }
                Ok(())
            }
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            Output::Board(painter) => painter.finish(),
            Output::Changes {
                mut next,
                columns,
                keyed,
                ..
            } => {
                if keyed.is_none() {
                    next.start(&Layout::new(columns))?;
                }
                next.finish()
            }
        }
    }
}

/// A row of the board.
struct Line {
    /// The order rows were first put in, which they are shown in without a `sort`.
    seen: u64,
    cells: Vec<Cell>,
    order: Vec<Value<'static>>,
    /// When each cell last changed, if since the board was first drawn.
    changed: Vec<Option<Instant>>,
}

/// The rows a terminal shows, which the pipeline changes and a thread draws.
#[derive(Default)]
struct Board {
    columns: Vec<String>,
    rows: HashMap<usize, Line>,
    seen: u64,
    directions: Vec<Direction>,
    limit: Option<u64>,
    /// Whether anything changed since the last draw, and whether it has been drawn.
    dirty: bool,
    drawn: bool,
    stopped: bool,
}

/// The header of the board for `columns`, where a column without a name has its
/// position from 1.
fn headed(columns: &[Option<String>]) -> Vec<String> {
    let name = |(position, name): (usize, &Option<String>)| name.clone().unwrap_or_else(|| (position + 1).to_string());
    columns.iter().enumerate().map(name).collect()
}

/// Puts the rows of a live stream on the board, and runs the thread that draws it.
struct Painter {
    board: Arc<Mutex<Board>>,
    drawer: Option<std::thread::JoinHandle<()>>,
}

fn locked(board: &Mutex<Board>) -> std::sync::MutexGuard<'_, Board> {
    board.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Leaves the alternate screen that the board is drawn on, and shows the cursor.
fn leave() {
    let mut out = io::stdout();
    let _ = write!(out, "\x1b[?25h\x1b[?1049l");
    let _ = out.flush();
}

impl Painter {
    fn new() -> Painter {
        Painter {
            board: Arc::new(Mutex::new(Board::default())),
            drawer: None,
        }
    }

    fn start(&mut self, columns: Vec<Option<String>>, directions: Vec<Direction>, limit: Option<u64>) -> Result<()> {
        {
            let mut board = locked(&self.board);
            board.columns = headed(&columns);
            board.directions = directions;
            board.limit = limit;
            board.dirty = true;
        }
        let mut out = io::stdout();
        write!(out, "\x1b[?1049h\x1b[?25l")?;
        out.flush()?;
        let stop = self.board.clone();
        crate::interrupt::on_interrupt(Box::new(move || {
            let mut board = locked(&stop);
            if !board.stopped {
                board.stopped = true;
                drop(board);
                leave();
            }
        }));
        let board = self.board.clone();
        self.drawer = Some(std::thread::spawn(move || draw_until_stopped(&board)));
        Ok(())
    }

    fn put(
        &mut self,
        names: &[Option<String>],
        key: Option<usize>,
        order: Option<Vec<Value<'static>>>,
        values: Vec<Value<'static>>,
    ) {
        let mut board = locked(&self.board);
        if board.columns.len() < names.len() {
            board.columns = headed(names);
        }
        let now = board.drawn.then(Instant::now);
        let cells: Vec<Cell> = values.into_iter().map(Cell::of).collect();
        let key = match key {
            Some(key) => key,
            None => board.seen as usize | 1 << (usize::BITS - 1),
        };
        let seen = board.seen;
        board.seen += 1;
        let order = order.unwrap_or_default();
        match board.rows.get_mut(&key) {
            Some(line) => {
                for (place, cell) in cells.iter().enumerate() {
                    let same = line.cells.get(place).is_some_and(|old| old.text == cell.text);
                    if !same {
                        if line.changed.len() <= place {
                            line.changed.resize(place + 1, None);
                        }
                        line.changed[place] = now;
                    }
                }
                line.cells = cells;
                line.order = order;
            }
            None => {
                let changed = vec![now; cells.len()];
                board.rows.insert(
                    key,
                    Line {
                        seen,
                        cells,
                        order,
                        changed,
                    },
                );
            }
        }
        // Of a stream without keys or order, the oldest rows go once there are too many.
        if board.directions.is_empty() && board.rows.len() > KEPT + KEPT / 10 {
            let mut seen: Vec<(u64, usize)> = board.rows.iter().map(|(key, line)| (line.seen, *key)).collect();
            seen.sort_unstable();
            let excess = board.rows.len() - KEPT;
            for (_, key) in seen.into_iter().take(excess) {
                board.rows.remove(&key);
            }
        }
        board.dirty = true;
    }

    fn remove(&mut self, key: usize) {
        let mut board = locked(&self.board);
        board.rows.remove(&key);
        board.dirty = true;
    }

    /// Stops the thread, leaves the screen it drew on, and writes the board once more
    /// where it stays.
    fn finish(mut self) -> Result<()> {
        locked(&self.board).stopped = true;
        if let Some(drawer) = self.drawer.take() {
            let _ = drawer.join();
            leave();
        }
        let board = locked(&self.board);
        let text = drawn(&board, None, None, Instant::now());
        let mut out = io::stdout();
        out.write_all(text.as_bytes())?;
        out.flush()?;
        Ok(())
    }
}

/// What the thread of the board keeps between draws to mark the rows that moved.
#[derive(Default)]
struct Moves {
    /// The place of each row in the order when the board was last drawn, and when.
    places: HashMap<usize, usize>,
    drawn: Option<Instant>,
    /// Of each marked row, whether it moved up, and when its values changed.
    marks: HashMap<usize, (bool, Instant)>,
}

impl Moves {
    /// Marks each row of `ordered` whose place changed because its own values did.
    fn note(&mut self, ordered: &[(usize, &Line)], now: Instant) {
        let mut places = HashMap::with_capacity(ordered.len());
        for (place, (key, line)) in ordered.iter().enumerate() {
            places.insert(*key, place);
            let changed = line.changed.iter().flatten().max().copied();
            let moved = self.places.get(key).filter(|was| **was != place);
            if let (Some(was), Some(changed)) = (moved, changed) {
                if self.drawn.is_none_or(|drawn| changed > drawn) {
                    self.marks.insert(*key, (place < *was, changed));
                }
            }
        }
        self.marks
            .retain(|key, (_, at)| places.contains_key(key) && now.duration_since(*at) < LIT);
        self.places = places;
        self.drawn = Some(now);
    }
}

/// The thread of the board: draws it whenever it changed, or while a lit value fades.
fn draw_until_stopped(board: &Mutex<Board>) {
    let mut out = io::stdout();
    let mut moves = Moves::default();
    // Until when a value drawn lit is to be drawn again unlit, if one is.
    let mut lit_until = None;
    let mut size = None;
    loop {
        std::thread::sleep(PAUSE);
        // A terminal that gives no size, as a pseudo-terminal may, has none.
        let screen = crossterm::terminal::size()
            .ok()
            .filter(|(width, height)| *width > 0 && *height > 0);
        let now = Instant::now();
        let text = {
            let mut board = locked(board);
            if board.stopped {
                return;
            }
            let fading = lit_until.is_some_and(|until| now <= until + PAUSE);
            if !board.dirty && !fading && screen == size {
                continue;
            }
            board.dirty = false;
            board.drawn = true;
            size = screen;
            lit_until = latest(&board).map(|last| last + LIT);
            drawn(
                &board,
                screen.map(|(width, height)| (width as usize, height as usize)),
                Some(&mut moves),
                now,
            )
        };
        let _ = write!(out, "\x1b[H{text}\x1b[J");
        let _ = out.flush();
    }
}

/// When a value on the board last changed.
fn latest(board: &Board) -> Option<Instant> {
    board
        .rows
        .values()
        .flat_map(|line| line.changed.iter().flatten())
        .max()
        .copied()
}

/// The board as text: a table of its rows in order, cut to the first `limit`, and on a
/// `screen` of a width and height to what fits, with a line under it. With `moves`, as
/// the board is drawn live, the values that changed in the last second are coloured,
/// and the rows that moved are marked in a margin.
fn drawn(board: &Board, screen: Option<(usize, usize)>, moves: Option<&mut Moves>, now: Instant) -> String {
    let style = Style::chosen();
    let colour = moves.is_some() && !grid::no_colour();
    let mut ordered: Vec<(usize, &Line)> = board.rows.iter().map(|(key, line)| (*key, line)).collect();
    ordered.sort_by(|(_, a), (_, b)| {
        crate::sort::order("sort", &a.order, &b.order, &board.directions)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.seen.cmp(&b.seen))
    });
    let marks = moves.map(|moves| {
        moves.note(&ordered, now);
        &moves.marks
    });
    let mut lines = ordered;
    let total = lines.len();
    if let Some(limit) = board.limit {
        lines.truncate(limit as usize);
    }
    if let Some((_, height)) = screen {
        let room = height.saturating_sub(5).max(1);
        if lines.len() > room {
            // Without an order the newest rows are shown, and with one the first.
            match board.directions.is_empty() && board.limit.is_none() {
                true => lines = lines.split_off(lines.len() - room),
                false => lines.truncate(room),
            }
        }
    }
    let count = board
        .columns
        .len()
        .max(lines.iter().map(|(_, line)| line.cells.len()).max().unwrap_or(0));
    let mut widths: Vec<usize> = (0..count)
        .map(|place| board.columns.get(place).map_or(0, |name| grid::width(name)))
        .collect();
    let mut right = vec![true; count];
    for (_, line) in &lines {
        for (place, cell) in line.cells.iter().enumerate() {
            widths[place] = widths[place].max(grid::width(&cell.text));
            right[place] &= cell.number;
        }
    }
    for width in &mut widths {
        *width = (*width).min(40);
    }
    let rule = |[left, joint, end]: [char; 3], horizontal: char| {
        let mut text = String::new();
        for (place, width) in widths.iter().enumerate() {
            text.push(if place == 0 { left } else { joint });
            text.extend(std::iter::repeat_n(horizontal, width + 2));
        }
        text.push(end);
        text
    };
    let row = |cells: Vec<(String, bool, Option<&str>)>| {
        let mut text = String::new();
        for (place, (cell, number, paint)) in cells.into_iter().enumerate() {
            let width = widths[place];
            let cell = grid::fitted(&cell, width, style.more);
            let padding = " ".repeat(width.saturating_sub(grid::width(&cell)));
            let cell = match paint {
                Some(paint) => format!("{paint}{cell}\x1b[0m"),
                None => cell,
            };
            text.push(style.vertical);
            text.push(' ');
            match number {
                true => text.extend([padding, cell]),
                false => text.extend([cell, padding]),
            }
            text.push(' ');
        }
        text.push(style.vertical);
        text
    };
    // The margin of each line, which is a mark on a row that moved.
    let margin = |key: Option<usize>| -> String {
        let Some(marks) = marks else {
            return String::new();
        };
        match key.and_then(|key| marks.get(&key)) {
            Some((true, _)) if colour => "\x1b[1;32m▲\x1b[0m ".to_string(),
            Some((false, _)) if colour => "\x1b[1;31m▼\x1b[0m ".to_string(),
            Some((true, _)) => "▲ ".to_string(),
            Some((false, _)) => "▼ ".to_string(),
            None => "  ".to_string(),
        }
    };
    let mut out = Vec::new();
    if !style.markdown {
        out.push(margin(None) + &rule(style.top, style.horizontal));
    }
    let header = (0..count)
        .map(|place| {
            let name = board.columns.get(place).cloned().unwrap_or_default();
            (name, right[place], colour.then_some(grid::HEADER))
        })
        .collect();
    out.push(margin(None) + &row(header));
    out.push(margin(None) + &rule(style.middle, style.under_header));
    for (key, line) in &lines {
        let cells = (0..count)
            .map(|place| {
                let text = line.cells.get(place).map(|cell| cell.text.clone()).unwrap_or_default();
                let changed = line.changed.get(place).copied().flatten();
                let paint = match changed {
                    Some(at) if colour && now.duration_since(at) < LIT => Some("\x1b[1;33m"),
                    _ => None,
                };
                (text, right[place], paint)
            })
            .collect();
        out.push(margin(Some(*key)) + &row(cells));
    }
    if !style.markdown {
        out.push(margin(None) + &rule(style.bottom, style.horizontal));
    }
    if screen.is_some() {
        let shown = match lines.len() < total {
            true => format!("{} of {total} rows", lines.len()),
            false => format!("{total} rows"),
        };
        let status = format!("live · {shown} · Ctrl-C to stop");
        out.push(match colour {
            true => format!("{}\x1b[2m{status}\x1b[0m", margin(None)),
            false => margin(None) + &status,
        });
    }
    let width = screen.map(|(width, _)| width);
    let mut text = String::new();
    for line in out {
        match width {
            Some(width) => text.push_str(&cut(&line, width)),
            None => text.push_str(&line),
        }
        text.push_str(if screen.is_some() { "\x1b[K\n" } else { "\n" });
    }
    text
}

/// `line` cut to `width` columns of the terminal, keeping its colour codes whole.
fn cut(line: &str, width: usize) -> String {
    let mut text = String::new();
    let mut used = 0;
    let mut chars = line.chars().peekable();
    while let Some(letter) = chars.next() {
        if letter == '\x1b' {
            text.push(letter);
            for code in chars.by_ref() {
                text.push(code);
                if code.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        let size = grid::width(&letter.to_string());
        if used + size > width {
            text.push_str("\x1b[0m");
            break;
        }
        used += size;
        text.push(letter);
    }
    text
}

/// Checks that a live stream can read `source`: one input, in a format that is read a
/// row at a time.
pub fn readable(source: &crate::format::Source) -> Result<()> {
    use crate::format::Format;
    if source.inputs.len() > 1 {
        bail!("live: a live stream reads one input, not {}", source.inputs.len());
    }
    let format = source.format();
    let rows = match format {
        Format::Csv | Format::Tsv | Format::Json | Format::Logfmt => true,
        Format::Text => matches!(source.record.as_deref(), None | Some("\n") | Some("\\n")),
        _ => false,
    };
    if !rows {
        bail!(
            "live: a live stream reads CSV, TSV, JSON lines, logfmt or text, not {}",
            format.name()
        );
    }
    Ok(())
}

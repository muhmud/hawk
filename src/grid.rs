//! Writes rows as a table drawn for a person to read, for `Format::Table`, in the
//! styles `box`, `ascii` and `markdown`:
//!
//!   ╭────┬──────────╮       +----+----------+       | id | customer |
//!   │ id │ customer │       | id | customer |       |---:|----------|
//!   ┝━━━━┿━━━━━━━━━━┥       +----+----------+       |  1 | ann      |
//!   │  1 │ ann      │       |  1 | ann      |
//!   ╰────┴──────────╯       +----+----------+
//!
//! header  the names of the columns, in bold green on a terminal unless `NO_COLOR`
//!         is set; see `HEADER`.
//! cell    the text of one value, on one line: a line break, a tab or another control
//!         character is written as an escape, e.g. `\n`.
//! width   how many terminal columns text takes, where a wide character such as `字`
//!         takes two and a combining mark none.
//! limit   the width of the terminal, when the table is written to one. Wide columns
//!         are cut short to fit it, and then columns are dropped from the right.
//! batch   the rows drawn as one table. It is every row, unless an input listens: then
//!         a batch is drawn once it has `BATCH_ROWS` rows or is `BATCH_AGE` old, and
//!         each batch has its own widths.
//! pager   a program such as `less` that shows a table too tall or too wide for the
//!         terminal. The table is then drawn whole, without the limit.
//! lone    a table of one row and one column, which a `Grid` with `Look::lone_as_text`
//!         writes as the text of its value and a line break.
//! hidden  columns left out to fit the limit. A column of `more` stands for those to
//!         the right, and the top rule counts them, e.g. `╭──┬── +13 → ╮`; see
//!         `labelled()`.

use std::io::{BufWriter, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::format::Look;
use crate::listen;
use crate::record::{Layout, Record};
use crate::scalar::Scalar;
use crate::stage::Stage;
use crate::value::Value;

/// A column that is cut short to fit the limit keeps at least this width.
const NARROWEST: usize = 10;

const BATCH_ROWS: usize = 1000;
const BATCH_AGE: Duration = Duration::from_secs(1);

/// Whether a table ends with a count of its rows, e.g. `(3 rows)`.
static FOOTER: AtomicBool = AtomicBool::new(false);

pub fn show_footer(show: bool) {
    FOOTER.store(show, Ordering::Relaxed);
}

/// The style of a table whose output does not choose one, as an index into `STYLES`.
static STYLE: AtomicU8 = AtomicU8::new(0);

/// Whether a table that does not fit the terminal may be shown in a pager.
static PAGING: AtomicBool = AtomicBool::new(true);

const STYLES: [(&str, Style); 3] = [
    ("box", Style::BOX),
    ("ascii", Style::ASCII),
    ("markdown", Style::MARKDOWN),
];

/// The names of the table styles, for `--table-style`.
pub const STYLE_NAMES: [&str; 3] = ["box", "ascii", "markdown"];

/// Makes the style called `name` the one for tables whose output does not choose one.
pub fn set_style(name: &str) {
    if let Some(index) = STYLES.iter().position(|(known, _)| *known == name) {
        STYLE.store(index as u8, Ordering::Relaxed);
    }
}

pub fn allow_pager(allow: bool) {
    PAGING.store(allow, Ordering::Relaxed);
}

/// What shows a table too large for the terminal.
enum Pager {
    /// hawk's own; see `page`.
    Own,
    /// A program such as `less`, which the table is written to.
    Command(String),
}

/// The pager for a table too large for the terminal: the command `$HAWK_PAGER`, or
/// hawk's own. There is none if paging is off or `$HAWK_PAGER` is empty.
fn pager() -> Option<Pager> {
    if !PAGING.load(Ordering::Relaxed) {
        return None;
    }
    match std::env::var("HAWK_PAGER") {
        Ok(command) => (!command.trim().is_empty()).then_some(Pager::Command(command)),
        Err(_) => Some(Pager::Own),
    }
}

/// What starts the text of a column's name on a terminal: bold green.
pub const HEADER: &str = "\x1b[1;32m";

/// Whether colour is left out, as `NO_COLOR` asks when it is set and not empty.
pub fn no_colour() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
}

/// The size in columns and lines of the terminal that a table is written to.
#[derive(Clone, Copy)]
pub struct Screen {
    pub width: usize,
    pub height: usize,
}

/// The characters a table is drawn with.
#[derive(Clone, Copy)]
pub struct Style {
    /// Whether the table is Markdown: it has no top or bottom rule, always has a header,
    /// and marks a column set to the right with a `:` in the rule under the header.
    pub markdown: bool,
    pub horizontal: char,
    pub vertical: char,
    /// The line of the rule under the header, which `box` draws heavy.
    pub under_header: char,
    /// The corners and joints of the top, middle and bottom rules, left to right.
    pub top: [char; 3],
    pub middle: [char; 3],
    pub bottom: [char; 3],
    /// What stands for text that was cut off, and for dropped columns.
    pub more: &'static str,
    /// The arrows that point to hidden columns on the left and the right.
    pub arrows: [&'static str; 2],
}

impl Style {
    pub const MARKDOWN: Style = Style {
        markdown: true,
        horizontal: '-',
        vertical: '|',
        under_header: '-',
        top: ['|', '|', '|'],
        middle: ['|', '|', '|'],
        bottom: ['|', '|', '|'],
        more: "...",
        arrows: ["<-", "->"],
    };
    pub const ASCII: Style = Style {
        markdown: false,
        horizontal: '-',
        vertical: '|',
        under_header: '-',
        top: ['+', '+', '+'],
        middle: ['+', '+', '+'],
        bottom: ['+', '+', '+'],
        more: "...",
        arrows: ["<-", "->"],
    };
    pub const BOX: Style = Style {
        markdown: false,
        horizontal: '─',
        vertical: '│',
        under_header: '━',
        top: ['╭', '┬', '╮'],
        middle: ['┝', '┿', '┥'],
        bottom: ['╰', '┴', '╯'],
        more: "…",
        arrows: ["←", "→"],
    };

    /// The style of a table whose output does not choose one; see `set_style()`.
    pub fn chosen() -> Style {
        STYLES[STYLE.load(Ordering::Relaxed) as usize].1
    }

    /// The style called `name`, e.g. `ascii`.
    pub fn named(name: &str) -> Option<Style> {
        STYLES.iter().find(|(known, _)| *known == name).map(|(_, style)| *style)
    }
}

#[derive(Clone, Default)]
pub struct Cell {
    pub text: String,
    /// Whether the value is a number, or there is none. A column of these is set to the
    /// right.
    pub number: bool,
}

impl Cell {
    pub fn of(value: Value<'_>) -> Cell {
        let value = value.infer();
        let number = matches!(
            value,
            Value::Null
                | Value::Int(_)
                | Value::Float(_)
                | Value::Scalar(Scalar::Int128(_) | Scalar::Decimal(_) | Scalar::Money(..))
        );
        let mut text = String::new();
        for letter in value.text().chars() {
            match letter {
                '\n' => text.push_str("\\n"),
                '\r' => text.push_str("\\r"),
                '\t' => text.push_str("\\t"),
                letter if letter.is_control() => text.push_str(&format!("\\u{{{:x}}}", letter as u32)),
                letter => text.push(letter),
            }
        }
        Cell { text, number }
    }
}

/// The text of a row's cell in `column`, which is empty if the row is shorter than that.
fn cell(row: &[Cell], column: usize) -> &str {
    row.get(column).map_or("", |cell| cell.text.as_str())
}

/// The columns of a terminal that `text` takes.
pub fn width(text: &str) -> usize {
    text.width()
}

/// `text` cut to at most `width`, ending with `more` if anything was cut.
pub fn fitted(text: &str, width: usize, more: &str) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let room = width.saturating_sub(more.width());
    let (mut kept, mut used) = (String::new(), 0);
    for letter in text.chars() {
        used += letter.width().unwrap_or(0);
        if used > room {
            break;
        }
        kept.push(letter);
    }
    kept + more
}

/// The pieces of a top `rule` with the counts of hidden columns written over it:
/// `left` after its left corner and `right` before its right corner, e.g.
/// `╭─ ← 3 ──┬──── +13 → ─╮`. Each piece says whether it is a count. A count that does
/// not fit is left out, the left one first.
pub fn labelled(rule: &str, left: Option<String>, right: Option<String>) -> Vec<(String, bool)> {
    let chars: Vec<char> = rule.chars().collect();
    let room = chars.len();
    let padded = |count: Option<String>| count.map(|count| format!(" {count} "));
    let (mut left, mut right) = (padded(left), padded(right));
    let taken = |label: &Option<String>| label.as_ref().map_or(0, |label| label.chars().count());
    // A count leaves two characters of the rule at the corner it is by, and two
    // between it and the other count.
    let fits = |left: &Option<String>, right: &Option<String>| 2 + taken(left) + 2 + taken(right) + 2 <= room;
    if !fits(&left, &right) {
        left = None;
    }
    if !fits(&left, &right) {
        right = None;
    }
    let text = |from: usize, to: usize| (chars[from..to].iter().collect::<String>(), false);
    let mut pieces = Vec::new();
    let mut at = 0;
    if let Some(left) = left {
        pieces.push(text(0, 2));
        at = 2 + left.chars().count();
        pieces.push((left, true));
    }
    match right {
        Some(right) => {
            let end = room - 2 - right.chars().count();
            pieces.push(text(at, end));
            pieces.push((right, true));
            pieces.push(text(room - 2, room));
        }
        None => pieces.push(text(at, room)),
    }
    pieces.retain(|(piece, _)| !piece.is_empty());
    pieces
}

/// The widths to give columns of the `natural` widths so that the table fits `limit`,
/// and how many of the columns to show. The widest columns are narrowed first, to no
/// less than `NARROWEST`, and if that is not enough, columns are dropped from the right
/// and one of the width of `more` stands for them.
fn fit(natural: &[usize], limit: Option<usize>, more: usize) -> (Vec<usize>, usize) {
    let mut widths = natural.to_vec();
    let Some(limit) = limit else {
        return (widths, natural.len());
    };
    // Each column takes its width, two spaces and a rule, and one more rule ends the row.
    let total = |widths: &[usize]| widths.iter().sum::<usize>() + 3 * widths.len() + 1;
    while total(&widths) > limit {
        let widest = widths.iter().copied().max().unwrap_or(0);
        if widest <= NARROWEST {
            break;
        }
        let next = widths
            .iter()
            .copied()
            .filter(|width| *width < widest)
            .max()
            .unwrap_or(0);
        let sharing = widths.iter().filter(|width| **width == widest).count();
        let excess = (total(&widths) - limit).div_ceil(sharing);
        let narrowed = widest.saturating_sub(excess).max(next).max(NARROWEST);
        for width in widths.iter_mut().filter(|width| **width == widest) {
            *width = narrowed;
        }
    }
    let mut shown = widths.len();
    while shown > 1 && total(&widths[..shown]) + if shown < widths.len() { more + 3 } else { 0 } > limit {
        shown -= 1;
    }
    widths.truncate(shown);
    (widths, shown)
}

/// The columns of the rows held by a `Grid`.
enum Columns {
    /// The same for every row, with the names from the layout.
    Known(Vec<Option<String>>),
    /// Named by each record. The columns are every name seen, in the order first seen.
    InRecords(Vec<String>),
    /// By position, with as many columns as the longest row.
    Positional,
}

/// Holds every row pushed into it, and draws them as a table when the input ends.
pub struct Grid {
    writer: BufWriter<Box<dyn Write>>,
    style: Style,
    limit: Option<usize>,
    /// The terminal the table is written to, if a pager may show it.
    screen: Option<Screen>,
    /// The text of the first row's only value, if the row has one value and a lone
    /// table is written as text.
    lone: Option<String>,
    lone_as_text: bool,
    /// Whether the header is coloured: on a terminal, unless `no_colour()`.
    colour: bool,
    columns: Columns,
    rows: Vec<Vec<Cell>>,
    /// When the batch before this one was drawn.
    drawn: Instant,
    /// How many rows the batches drawn so far had.
    written: usize,
}

impl Grid {
    /// `screen` is the terminal the table is written to, if it is written to one. The
    /// table is cut to fit its width, or shown whole in a pager.
    pub fn new(writer: Box<dyn Write>, look: Look, screen: Option<Screen>) -> Self {
        Grid {
            writer: BufWriter::new(writer),
            style: look.style.unwrap_or(STYLES[STYLE.load(Ordering::Relaxed) as usize].1),
            limit: screen.map(|screen| screen.width),
            screen,
            lone: None,
            lone_as_text: look.lone_as_text,
            colour: screen.is_some() && !no_colour(),
            columns: Columns::Positional,
            rows: Vec::new(),
            drawn: Instant::now(),
            written: 0,
        }
    }

    /// Writes a rule of `horizontal`. `ends` says which columns are set to the right,
    /// for a style that marks them in the rule.
    fn rule(
        &mut self,
        widths: &[usize],
        [left, joint, right]: [char; 3],
        horizontal: char,
        ends: &[bool],
    ) -> Result<()> {
        self.counted_rule(widths, [left, joint, right], horizontal, ends, 0)
    }

    /// Writes a rule as `rule()` does, with the count of `hidden` columns over it.
    fn counted_rule(
        &mut self,
        widths: &[usize],
        [left, joint, right]: [char; 3],
        horizontal: char,
        ends: &[bool],
        hidden: usize,
    ) -> Result<()> {
        let mut line = String::new();
        for (place, width) in widths.iter().enumerate() {
            line.push(if place == 0 { left } else { joint });
            let marked = self.style.markdown && ends.get(place) == Some(&true);
            line.extend(std::iter::repeat_n(horizontal, width + 2 - marked as usize));
            line.extend(marked.then_some(':'));
        }
        line.push(right);
        if hidden > 0 {
            let count = format!("+{hidden} {}", self.style.arrows[1]);
            line = labelled(&line, None, Some(count))
                .into_iter()
                .map(|(piece, _)| piece)
                .collect();
        }
        writeln!(self.writer, "{line}")?;
        Ok(())
    }

    /// Writes one row of `cells`, each cut and padded to its width. `right` says which
    /// columns are set to the right, and `header` whether it is the header row.
    fn row(&mut self, cells: &[&str], widths: &[usize], right: &[bool], header: bool) -> Result<()> {
        let vertical = self.style.vertical;
        let mut line = String::new();
        for ((cell, width), right) in cells.iter().zip(widths).zip(right) {
            let cell = match self.style.markdown {
                true => cell.replace('|', "\\|"),
                false => cell.to_string(),
            };
            let text = fitted(&cell, *width, self.style.more);
            let padding = " ".repeat(width.saturating_sub(text.width()));
            line.push(vertical);
            line.push(' ');
            let text = match header && self.colour {
                true => format!("{HEADER}{text}\x1b[0m"),
                false => text,
            };
            match right {
                true => line.extend([padding.as_str(), text.as_str()]),
                false => line.extend([text.as_str(), padding.as_str()]),
            }
            line.push(' ');
        }
        line.push(vertical);
        writeln!(self.writer, "{line}")?;
        Ok(())
    }
}

impl Stage for Grid {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.columns = match layout.columns() {
            Some(columns) => Columns::Known(columns.to_vec()),
            None if layout.names_in_records() => Columns::InRecords(Vec::new()),
            None => Columns::Positional,
        };
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = match &mut self.columns {
            Columns::InRecords(names) if record.named() => {
                let mut row = vec![Cell::default(); names.len()];
                for position in 0..record.len() {
                    let Some(name) = record.name(position) else {
                        continue;
                    };
                    let cell = Cell::of(record.get(position));
                    match names.iter().position(|known| known == name) {
                        Some(place) => row[place] = cell,
                        None => {
                            names.push(name.to_string());
                            row.push(cell);
                        }
                    }
                }
                row
            }
            _ => (0..record.len())
                .map(|position| Cell::of(record.get(position)))
                .collect(),
        };
        if self.lone_as_text && self.rows.is_empty() && self.written == 0 && record.len() == 1 {
            self.lone = Some(record.get(0).infer().text().into_owned());
        }
        self.rows.push(row);
        if listen::live() && (self.rows.len() >= BATCH_ROWS || self.drawn.elapsed() >= BATCH_AGE) {
            self.draw()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let whole = self.written == 0;
        let lone = whole && self.rows.len() == 1 && self.header().is_none_or(|header| header.len() == 1);
        if let Some(text) = self.lone.take().filter(|_| lone) {
            writeln!(self.writer, "{text}")?;
            self.writer.flush()?;
            return Ok(());
        }
        if whole && self.paged()? {
            return Ok(());
        }
        if !self.rows.is_empty() || whole {
            self.draw()?;
        }
        self.footer()
    }
}

/// Holds the rows of a table for the full-screen REPL, which draws them itself, and
/// gives them to it with `io::show()` at the end. A lone table is given as text, as a
/// `Grid` writes it.
pub struct Capture {
    columns: Columns,
    /// The most fields a row had, for rows without names.
    width: usize,
    rows: crate::blocks::Blocks,
    lone_as_text: bool,
}

impl Capture {
    pub fn new(lone_as_text: bool) -> Self {
        Capture {
            columns: Columns::Positional,
            width: 0,
            rows: crate::blocks::Blocks::default(),
            lone_as_text,
        }
    }
}

impl Stage for Capture {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        self.columns = match layout.columns() {
            Some(columns) => Columns::Known(columns.to_vec()),
            None if layout.names_in_records() => Columns::InRecords(Vec::new()),
            None => Columns::Positional,
        };
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        crate::io::check()?;
        if let Columns::InRecords(names) = &mut self.columns {
            for position in 0..record.len() {
                if let Some(name) = record.name(position) {
                    if !names.iter().any(|known| known == name) {
                        names.push(name.to_string());
                    }
                }
            }
        }
        self.width = self.width.max(record.len());
        self.rows.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        self.rows.finish()?;
        let rows = std::mem::take(&mut self.rows);
        let (names, by_name) = match std::mem::replace(&mut self.columns, Columns::Positional) {
            Columns::Known(names) => (
                names.iter().any(Option::is_some).then(|| {
                    names
                        .iter()
                        .enumerate()
                        .map(|(position, name)| name.clone().unwrap_or((position + 1).to_string()))
                        .collect()
                }),
                false,
            ),
            Columns::InRecords(names) => (Some(names), true),
            Columns::Positional => (None, false),
        };
        let columns = names.as_ref().map_or(self.width, Vec::len);
        if self.lone_as_text && rows.len() == 1 && columns == 1 {
            let mut text = String::new();
            rows.visit(0, 1, &mut |record| {
                let value = match by_name {
                    true => names
                        .as_ref()
                        .and_then(|names| record.field(&names[0]))
                        .unwrap_or(Value::Null),
                    false => record.get(0),
                };
                text = value.infer().text().into_owned();
            });
            crate::io::show(crate::io::Shown::Text(text + "\n"));
            return Ok(());
        }
        crate::io::show(crate::io::Shown::Table { names, by_name, rows });
        Ok(())
    }
}

/// Whether `error` is a write to a pipe whose reader has gone.
fn broken_pipe(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::BrokenPipe)
}

impl Grid {
    /// The names of the columns, if any column has one.
    fn header(&self) -> Option<Vec<String>> {
        match &self.columns {
            Columns::Known(names) if names.iter().any(Option::is_some) => Some(
                names
                    .iter()
                    .enumerate()
                    .map(|(position, name)| name.clone().unwrap_or((position + 1).to_string()))
                    .collect(),
            ),
            Columns::InRecords(names) if !names.is_empty() => Some(names.clone()),
            _ => None,
        }
    }

    /// Shows the rows held in the pager, if there is one and the table is taller or
    /// wider than the screen. Returns whether it did.
    ///
    /// A command is run by `sh`, with `LESS` set to `SFRX` unless the user has set it:
    /// long lines are not wrapped, and a table that fits after all is left on screen.
    fn paged(&mut self) -> Result<bool> {
        let (Some(screen), Some(pager)) = (self.screen, pager()) else {
            return Ok(false);
        };
        let header = self.header();
        let count = self.rows.iter().map(Vec::len).max().unwrap_or(0);
        let width = |column: usize| {
            let named = header
                .as_ref()
                .and_then(|header| header.get(column))
                .map_or(0, |name| name.width());
            self.rows
                .iter()
                .map(|row| cell(row, column).width())
                .max()
                .unwrap_or(0)
                .max(named)
        };
        let count = count.max(header.as_ref().map_or(0, Vec::len));
        let wide = (0..count).map(width).sum::<usize>() + 3 * count + 1 > screen.width;
        let tall = self.rows.len() + 5 > screen.height;
        if !wide && !tall {
            return Ok(false);
        }
        let command = match pager {
            Pager::Own => {
                let rows = std::mem::take(&mut self.rows);
                crate::page::show(crate::page::Table::of_cells(header, rows, self.style))?;
                return Ok(true);
            }
            Pager::Command(command) => command,
        };
        let mut shell = Command::new("sh");
        shell.args(["-c", &command]).stdin(Stdio::piped());
        if std::env::var_os("LESS").is_none() {
            shell.env("LESS", "SFRX");
        }
        let Ok(mut child) = shell.spawn() else {
            return Ok(false);
        };
        let pipe: Box<dyn Write> = Box::new(child.stdin.take().expect("the pager's input is piped"));
        let screen_writer = std::mem::replace(&mut self.writer, BufWriter::new(pipe));
        self.limit = None;
        // The pager closes its input when the user leaves it, which is not an error.
        let drawn = self.draw().and_then(|()| self.footer());
        drop(std::mem::replace(&mut self.writer, screen_writer));
        child.wait()?;
        match drawn {
            Err(error) if !broken_pipe(&error) => Err(error),
            _ => Ok(true),
        }
    }

    fn footer(&mut self) -> Result<()> {
        if FOOTER.load(Ordering::Relaxed) {
            match self.written {
                1 => writeln!(self.writer, "(1 row)")?,
                rows => writeln!(self.writer, "({rows} rows)")?,
            }
        }
        self.writer.flush()?;
        Ok(())
    }

    /// Draws the rows held as a table, and holds none.
    fn draw(&mut self) -> Result<()> {
        let rows = std::mem::take(&mut self.rows);
        let count = rows.iter().map(Vec::len).max().unwrap_or(0);
        let header = self.header();
        let count = count.max(header.as_ref().map_or(0, Vec::len));
        let header = match header {
            None if self.style.markdown => Some((1..=count).map(|position| position.to_string()).collect()),
            header => header,
        };
        if count > 0 {
            let mut natural = vec![0; count];
            let mut right = vec![!rows.is_empty(); count];
            for column in 0..count {
                natural[column] = header.as_ref().map_or(0, |header| header[column].width());
                for row in &rows {
                    natural[column] = natural[column].max(cell(row, column).width());
                    right[column] &= row.get(column).is_none_or(|cell| cell.number);
                }
                right[column] &= rows.iter().any(|row| !cell(row, column).is_empty());
            }
            let more = self.style.more;
            let (mut widths, shown) = fit(&natural, self.limit, more.width());
            if shown < count {
                widths.push(more.width());
                right.truncate(shown);
                right.push(false);
            }
            let dropped = (shown < count).then_some(more);
            let outer = !self.style.markdown;
            if outer {
                self.counted_rule(&widths, self.style.top, self.style.horizontal, &right, count - shown)?;
            }
            if let Some(header) = &header {
                let cells: Vec<&str> = header.iter().map(String::as_str).take(shown).chain(dropped).collect();
                self.row(&cells, &widths, &right, true)?;
                self.rule(&widths, self.style.middle, self.style.under_header, &right)?;
            }
            for row in &rows {
                let cells: Vec<&str> = (0..shown).map(|column| cell(row, column)).chain(dropped).collect();
                self.row(&cells, &widths, &right, false)?;
            }
            if outer && (!rows.is_empty() || header.is_none()) {
                self.rule(&widths, self.style.bottom, self.style.horizontal, &right)?;
            }
        }
        self.written += rows.len();
        self.drawn = Instant::now();
        self.writer.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a `Grid` with `look` writes for `rows` under the header `names`.
    fn drawn(look: &Look, names: &[&str], rows: &[&[&str]]) -> String {
        use std::sync::{Arc, Mutex};
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut grid = Grid::new(Box::new(Shared(written.clone())), look.clone(), None);
        grid.start(&Layout::named(names.iter().copied())).unwrap();
        for row in rows {
            let values: Vec<Value> = row.iter().map(|text| Value::Text((*text).into())).collect();
            grid.push(&values).unwrap();
        }
        grid.finish().unwrap();
        let bytes = written.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn one_value_alone_is_written_as_text_when_asked() {
        let lone = Look {
            style: Some(Style::ASCII),
            lone_as_text: true,
            ..Look::default()
        };
        assert_eq!(drawn(&lone, &["n"], &[&["a\tb"]]), "a\tb\n");
        assert!(drawn(&lone, &["n"], &[&["1"], &["2"]]).starts_with("+---+"));
        assert!(drawn(&lone, &["n", "m"], &[&["1", "2"]]).starts_with("+---+---+"));
        let table = Look {
            style: Some(Style::ASCII),
            lone_as_text: false,
            ..Look::default()
        };
        assert!(drawn(&table, &["n"], &[&["1"]]).starts_with("+---+"));
    }

    #[test]
    fn markdown_marks_columns_set_to_the_right() {
        let look = Look {
            style: Some(Style::MARKDOWN),
            lone_as_text: false,
            ..Look::default()
        };
        assert_eq!(
            drawn(&look, &["id", "name"], &[&["1", "a|b"], &["20", "c"]]),
            "| id | name |\n|---:|------|\n|  1 | a\\|b |\n| 20 | c    |\n"
        );
    }

    #[test]
    fn text_is_cut_by_its_width() {
        assert_eq!(fitted("hello", 5, "..."), "hello");
        assert_eq!(fitted("hello world", 8, "..."), "hello...");
        assert_eq!(fitted("日本語のテキスト", 7, "…"), "日本語…");
    }

    #[test]
    fn the_widest_columns_are_narrowed_first() {
        assert_eq!(fit(&[2, 40, 30], None, 3), (vec![2, 40, 30], 3));
        // 2 + 40 + 30 + 10 of rules is 82, which is 22 over.
        assert_eq!(fit(&[2, 40, 30], Some(60), 3), (vec![2, 24, 24], 3));
        assert_eq!(fit(&[2, 40, 30], Some(70), 3), (vec![2, 29, 29], 3));
    }

    #[test]
    fn hidden_columns_are_counted_over_the_top_rule() {
        let text = |pieces: Vec<(String, bool)>| pieces.into_iter().map(|(piece, _)| piece).collect::<String>();
        let rule = format!("╭{}╮", "─".repeat(20));
        let both = labelled(&rule, Some("← 3".into()), Some("+13 →".into()));
        assert_eq!(text(both.clone()), "╭─ ← 3 ────── +13 → ─╮");
        assert_eq!(both.iter().filter(|(_, count)| *count).count(), 2);
        assert_eq!(
            text(labelled(&rule, None, Some("+13 →".into()))),
            "╭──────────── +13 → ─╮"
        );
        // Too narrow for both, the left count is left out.
        let narrow = format!("╭{}╮", "─".repeat(12));
        assert_eq!(
            text(labelled(&narrow, Some("← 3".into()), Some("+13 →".into()))),
            "╭──── +13 → ─╮"
        );
        assert_eq!(text(labelled("╭──╮", None, Some("+13 →".into()))), "╭──╮");
    }

    #[test]
    fn columns_are_dropped_when_narrowing_is_not_enough() {
        // Each of four columns of 10 takes 13, and the dropped ones take 6.
        assert_eq!(fit(&[20, 20, 20, 20], Some(40), 3), (vec![10, 10], 2));
        assert_eq!(fit(&[20], Some(5), 3), (vec![10], 1));
    }
}

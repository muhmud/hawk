//! Writes rows as a table drawn for a person to read, for `Format::Table` and
//! `Format::Box`:
//!
//!   +----+----------+       ╭────┬──────────╮
//!   | id | customer |       │ id │ customer │
//!   +----+----------+       ├────┼──────────┤
//!   |  1 | ann      |       │  1 │ ann      │
//!   +----+----------+       ╰────┴──────────╯
//!
//! cell    the text of one value, on one line: a line break, a tab or another control
//!         character is written as an escape, e.g. `\n`.
//! width   how many terminal columns text takes, where a wide character such as `字`
//!         takes two and a combining mark none.
//! limit   the width of the terminal, when the table is written to one. Wide columns
//!         are cut short to fit it, and then columns are dropped from the right.
//! batch   the rows drawn as one table. It is every row, unless an input listens: then
//!         a batch is drawn once it has `BATCH_ROWS` rows or is `BATCH_AGE` old, and
//!         each batch has its own widths.

use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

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

/// The characters a table is drawn with.
#[derive(Clone, Copy)]
pub struct Style {
    horizontal: char,
    vertical: char,
    /// The corners and joints of the top, middle and bottom rules, left to right.
    top: [char; 3],
    middle: [char; 3],
    bottom: [char; 3],
    /// What stands for text that was cut off, and for dropped columns.
    more: &'static str,
}

impl Style {
    pub const ASCII: Style = Style {
        horizontal: '-',
        vertical: '|',
        top: ['+', '+', '+'],
        middle: ['+', '+', '+'],
        bottom: ['+', '+', '+'],
        more: "...",
    };
    pub const BOX: Style = Style {
        horizontal: '─',
        vertical: '│',
        top: ['╭', '┬', '╮'],
        middle: ['├', '┼', '┤'],
        bottom: ['╰', '┴', '╯'],
        more: "…",
    };
}

#[derive(Clone, Default)]
struct Cell {
    text: String,
    /// Whether the value is a number, or there is none. A column of these is set to the
    /// right.
    number: bool,
}

impl Cell {
    fn of(value: Value<'_>) -> Cell {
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

/// `text` cut to at most `width`, ending with `more` if anything was cut.
fn fitted(text: &str, width: usize, more: &str) -> String {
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
    columns: Columns,
    rows: Vec<Vec<Cell>>,
    /// When the batch before this one was drawn.
    drawn: Instant,
    /// How many rows the batches drawn so far had.
    written: usize,
}

impl Grid {
    /// `limit` is the width the table must fit, if it has one.
    pub fn new(writer: Box<dyn Write>, style: Style, limit: Option<usize>) -> Self {
        Grid {
            writer: BufWriter::new(writer),
            style,
            limit,
            columns: Columns::Positional,
            rows: Vec::new(),
            drawn: Instant::now(),
            written: 0,
        }
    }

    fn rule(&mut self, widths: &[usize], [left, joint, right]: [char; 3]) -> Result<()> {
        let mut line = String::new();
        for (place, width) in widths.iter().enumerate() {
            line.push(if place == 0 { left } else { joint });
            line.extend(std::iter::repeat_n(self.style.horizontal, width + 2));
        }
        line.push(right);
        writeln!(self.writer, "{line}")?;
        Ok(())
    }

    /// Writes one row of `cells`, each cut and padded to its width. `right` says which
    /// columns are set to the right.
    fn row(&mut self, cells: &[&str], widths: &[usize], right: &[bool]) -> Result<()> {
        let mut line = String::new();
        for ((cell, width), right) in cells.iter().zip(widths).zip(right) {
            let text = fitted(cell, *width, self.style.more);
            let padding = " ".repeat(width.saturating_sub(text.width()));
            line.push(self.style.vertical);
            line.push(' ');
            match right {
                true => line.extend([padding.as_str(), text.as_str()]),
                false => line.extend([text.as_str(), padding.as_str()]),
            }
            line.push(' ');
        }
        line.push(self.style.vertical);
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
        self.rows.push(row);
        if listen::live() && (self.rows.len() >= BATCH_ROWS || self.drawn.elapsed() >= BATCH_AGE) {
            self.draw()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if !self.rows.is_empty() || self.written == 0 {
            self.draw()?;
        }
        if FOOTER.load(Ordering::Relaxed) {
            match self.written {
                1 => writeln!(self.writer, "(1 row)")?,
                rows => writeln!(self.writer, "({rows} rows)")?,
            }
        }
        self.writer.flush()?;
        Ok(())
    }
}

impl Grid {
    /// Draws the rows held as a table, and holds none.
    fn draw(&mut self) -> Result<()> {
        let rows = std::mem::take(&mut self.rows);
        let count = rows.iter().map(Vec::len).max().unwrap_or(0);
        let header: Option<Vec<String>> = match &self.columns {
            Columns::Known(names) if names.iter().any(Option::is_some) => Some(
                names
                    .iter()
                    .enumerate()
                    .map(|(position, name)| name.clone().unwrap_or((position + 1).to_string()))
                    .collect(),
            ),
            Columns::InRecords(names) if !names.is_empty() => Some(names.clone()),
            _ => None,
        };
        let count = count.max(header.as_ref().map_or(0, Vec::len));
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
            self.rule(&widths, self.style.top)?;
            if let Some(header) = &header {
                let cells: Vec<&str> = header.iter().map(String::as_str).take(shown).chain(dropped).collect();
                self.row(&cells, &widths, &right)?;
                self.rule(&widths, self.style.middle)?;
            }
            for row in &rows {
                let cells: Vec<&str> = (0..shown).map(|column| cell(row, column)).chain(dropped).collect();
                self.row(&cells, &widths, &right)?;
            }
            if !rows.is_empty() || header.is_none() {
                self.rule(&widths, self.style.bottom)?;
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
    fn columns_are_dropped_when_narrowing_is_not_enough() {
        // Each of four columns of 10 takes 13, and the dropped ones take 6.
        assert_eq!(fit(&[20, 20, 20, 20], Some(40), 3), (vec![10, 10], 2));
        assert_eq!(fit(&[20], Some(5), 3), (vec![10], 1));
    }
}

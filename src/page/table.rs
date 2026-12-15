//! A table for the pager and the REPL, drawn from its rows as they are needed, so that
//! a table of millions of rows is drawn as quickly as one of ten.
//!
//! width    how many terminal columns a cell's text takes; see `grid`
//! sample   the rows a column's width is first worked out from, `SAMPLE` of them. A
//!          column widens when a wider cell is drawn.

use std::cell::RefCell;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::blocks::Blocks;
use crate::grid::{self, Cell};
use crate::value::Value;

/// The rows whose cells set the widths of columns at first.
const SAMPLE: usize = 500;

/// The widest a column is drawn. A longer cell is cut, ending with `…`.
pub const WIDEST: usize = 48;

/// Where a table's rows are held.
enum Rows {
    /// Records in blocks, as a snapshot holds them; `by_name` if each record names its
    /// fields.
    Blocks { rows: Blocks, by_name: bool },
    /// The cells of each row, as `grid::Grid` holds them.
    Cells(Vec<Vec<Cell>>),
}

pub struct Table {
    names: Option<Vec<String>>,
    rows: Rows,
    count: usize,
    columns: usize,
    /// The width of each column, and whether it holds numbers only.
    widths: RefCell<Vec<usize>>,
    numbers: RefCell<Vec<bool>>,
    /// The characters the table is drawn with, as `--table-style` chose.
    style: grid::Style,
}

impl Table {
    pub fn new(names: Option<Vec<String>>, by_name: bool, rows: Blocks) -> Table {
        let count = rows.len();
        let mut columns = names.as_ref().map_or(0, Vec::len);
        if names.is_none() {
            rows.visit(0, SAMPLE.min(count), &mut |record| columns = columns.max(record.len()));
        }
        let table = Table {
            widths: RefCell::new(
                (0..columns)
                    .map(|column| names.as_ref().map_or(0, |names| names[column].width().min(WIDEST)))
                    .collect(),
            ),
            numbers: RefCell::new(vec![true; columns]),
            style: grid::Style::chosen(),
            names,
            rows: Rows::Blocks { rows, by_name },
            count,
            columns,
        };
        table.cells(0, SAMPLE);
        table
    }

    /// A table of `rows` of cells, under `names`, drawn in `style`.
    pub fn of_cells(names: Option<Vec<String>>, rows: Vec<Vec<Cell>>, style: grid::Style) -> Table {
        let count = rows.len();
        let columns = rows
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .max(names.as_ref().map_or(0, Vec::len));
        let table = Table {
            widths: RefCell::new(
                (0..columns)
                    .map(|column| {
                        names
                            .as_ref()
                            .and_then(|names| names.get(column))
                            .map_or(0, |name| name.width().min(WIDEST))
                    })
                    .collect(),
            ),
            numbers: RefCell::new(vec![true; columns]),
            style,
            names,
            rows: Rows::Cells(rows),
            count,
            columns,
        };
        table.cells(0, SAMPLE);
        table
    }

    pub fn rows(&self) -> usize {
        self.count
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    /// The cells of `count` rows from row `start`, which widen the columns they are
    /// wider than.
    pub fn cells(&self, start: usize, count: usize) -> Vec<Vec<Cell>> {
        let out = self.cells_unwidened(start, count);
        let (mut widths, mut numbers) = (self.widths.borrow_mut(), self.numbers.borrow_mut());
        for row in &out {
            for (column, cell) in row.iter().enumerate() {
                widths[column] = widths[column].max(cell.text.width().min(WIDEST));
                numbers[column] &= cell.number;
            }
        }
        out
    }

    /// How many columns from `first` fit in `room`.
    pub fn columns_fitting(&self, first: usize, room: usize) -> usize {
        self.fitted(first, room).len()
    }

    /// The first cell of rows `start` to `end` that holds `lowered`, which is in lower
    /// case, ignoring case: its row and column. The rows are searched from the last if
    /// not `down`.
    pub fn find(&self, lowered: &str, start: usize, end: usize, down: bool) -> Option<(usize, usize)> {
        let cells = self.cells_unwidened(start, end.saturating_sub(start));
        let found = |(place, row): (usize, &Vec<Cell>)| {
            let column = row.iter().position(|cell| cell.text.to_lowercase().contains(lowered))?;
            Some((start + place, column))
        };
        match down {
            true => cells.iter().enumerate().find_map(found),
            false => cells.iter().enumerate().rev().find_map(found),
        }
    }

    /// The table as text, its cells divided by tabs and its rows by line breaks, with
    /// the names first; the rows from `start`, `count` of them.
    pub fn tsv(&self, start: usize, count: usize) -> String {
        let mut out = String::new();
        if let Some(names) = &self.names {
            out.push_str(&names.join("\t"));
            out.push('\n');
        }
        for row in self.cells_unwidened(start, count) {
            let texts: Vec<&str> = row.iter().map(|cell| cell.text.as_str()).collect();
            out.push_str(&texts.join("\t"));
            out.push('\n');
        }
        out
    }

    /// The cells of `count` rows from `start`, leaving the widths as they are.
    fn cells_unwidened(&self, start: usize, count: usize) -> Vec<Vec<Cell>> {
        let count = count.min(self.count.saturating_sub(start));
        let mut out = Vec::with_capacity(count);
        match &self.rows {
            Rows::Blocks { rows, by_name } => rows.visit(start, count, &mut |record| {
                out.push(
                    (0..self.columns)
                        .map(|column| {
                            let value = match (&self.names, by_name) {
                                (Some(names), true) => record.field(&names[column]).unwrap_or(Value::Null),
                                _ => record.get(column),
                            };
                            Cell::of(value)
                        })
                        .collect(),
                );
            }),
            Rows::Cells(rows) => {
                for row in &rows[start..start + count] {
                    let mut row = row.clone();
                    row.resize(self.columns, Cell::default());
                    out.push(row);
                }
            }
        }
        out
    }

    /// The columns from `first` that fit in `room` terminal columns with their borders,
    /// and the width each is drawn at. The first is cut to fit if it alone does not.
    fn fitted(&self, first: usize, room: usize) -> Vec<(usize, usize)> {
        let widths = self.widths.borrow();
        let mut fitted = Vec::new();
        // A row is drawn as `│ a │ b │`: one column for the left border, and three more
        // for each cell's border and spaces.
        let mut used = 1;
        for (column, width) in widths.iter().enumerate().skip(first) {
            if used + width + 3 > room {
                if fitted.is_empty() && room > used + 3 {
                    fitted.push((column, room - used - 3));
                }
                break;
            }
            fitted.push((column, *width));
            used += width + 3;
        }
        fitted
    }

    /// A rule across the columns `fitted`, with `joints` at its ends and between cells.
    /// `heavy` is whether it is drawn with the heavier line, as next to the header.
    fn rule(&self, fitted: &[(usize, usize)], joints: [char; 3], heavy: bool) -> Line<'static> {
        let horizontal = match heavy {
            true => self.style.heavy_horizontal,
            false => self.style.horizontal,
        };
        let numbers = self.numbers.borrow();
        let mut text = String::from(joints[0]);
        for (place, (column, width)) in fitted.iter().enumerate() {
            if place > 0 {
                text.push(joints[1]);
            }
            match self.style.markdown && numbers[*column] {
                true => text.extend(std::iter::repeat_n(horizontal, width + 1).chain([':'])),
                false => text.extend(std::iter::repeat_n(horizontal, width + 2)),
            }
        }
        text.push(joints[2]);
        Line::styled(text, Style::default().fg(Color::DarkGray))
    }

    /// A row of `texts`, one for each of the columns `fitted`, in bold with the
    /// heavier lines if it is the `header`. A cell that holds `mark` is highlighted.
    fn row(&self, fitted: &[(usize, usize)], texts: &[&str], header: bool, mark: Option<&str>) -> Line<'static> {
        let numbers = self.numbers.borrow();
        let border = Style::default().fg(Color::DarkGray);
        let style = match header {
            true => Style::default().add_modifier(Modifier::BOLD),
            false => Style::default(),
        };
        let vertical = match header {
            true => self.style.heavy_vertical,
            false => self.style.vertical,
        }
        .to_string();
        let mut spans = vec![Span::styled(vertical.clone(), border)];
        for ((column, width), text) in fitted.iter().zip(texts) {
            let style = match mark.is_some_and(|mark| holds(text, mark)) {
                true => style.bg(Color::Yellow).fg(Color::Black),
                false => style,
            };
            spans.push(Span::styled(
                format!(" {} ", padded(text, *width, numbers[*column])),
                style,
            ));
            spans.push(Span::styled(vertical.clone(), border));
        }
        Line::from(spans)
    }

    /// The lines above the rows, drawn from column `first` to fit `room`: the top rule,
    /// and the names with the rule under them when the columns have names.
    pub fn header(&self, first: usize, room: usize) -> Vec<Line<'static>> {
        let fitted = self.fitted(first, room);
        let mut lines = Vec::new();
        if !self.style.markdown {
            match self.names {
                Some(_) => lines.push(self.rule(&fitted, self.style.head, true)),
                None => lines.push(self.rule(&fitted, self.style.top, false)),
            }
        }
        if let Some(names) = &self.names {
            let texts: Vec<&str> = fitted.iter().map(|(column, _)| names[*column].as_str()).collect();
            lines.push(self.row(&fitted, &texts, true, None));
            lines.push(self.rule(&fitted, self.style.middle, true));
        }
        lines
    }

    /// The rule under the rows, if the style has one.
    pub fn footer(&self, first: usize, room: usize) -> Option<Line<'static>> {
        (!self.style.markdown).then(|| self.rule(&self.fitted(first, room), self.style.bottom, false))
    }

    /// How many lines a table takes besides its rows.
    pub fn frame_lines(&self) -> usize {
        match (self.style.markdown, self.names.is_some()) {
            (true, true) => 2,
            (true, false) => 0,
            (false, true) => 4,
            (false, false) => 2,
        }
    }

    /// The line of each row of `cells`, drawn from column `first` to fit `room`, with
    /// cells that hold `mark` highlighted.
    pub fn lines(&self, cells: &[Vec<Cell>], first: usize, room: usize, mark: Option<&str>) -> Vec<Line<'static>> {
        let fitted = self.fitted(first, room);
        cells
            .iter()
            .map(|row| {
                let texts: Vec<&str> = fitted
                    .iter()
                    .map(|(column, _)| row.get(*column).map_or("", |cell| cell.text.as_str()))
                    .collect();
                self.row(&fitted, &texts, false, mark)
            })
            .collect()
    }
}

/// Whether `text` holds `mark`, ignoring case.
fn holds(text: &str, mark: &str) -> bool {
    text.to_lowercase().contains(&mark.to_lowercase())
}

/// `text` cut and padded to `width`, set to the right if `right`.
fn padded(text: &str, width: usize, right: bool) -> String {
    let mut kept = String::new();
    let mut used = 0;
    let cut = text.width() > width;
    let room = if cut { width.saturating_sub(1) } else { width };
    for letter in text.chars() {
        let letter_width = letter.width().unwrap_or(0);
        if used + letter_width > room {
            break;
        }
        kept.push(letter);
        used += letter_width;
    }
    if cut {
        kept.push('…');
        used += 1;
    }
    let padding = " ".repeat(width.saturating_sub(used));
    match right {
        true => padding + &kept,
        false => kept + &padding,
    }
}

#[cfg(test)]
mod tests {
    use super::padded;

    #[test]
    fn cells_are_cut_and_padded_to_their_width() {
        assert_eq!(padded("abc", 5, false), "abc  ");
        assert_eq!(padded("7", 3, true), "  7");
        assert_eq!(padded("abcdef", 4, false), "abc…");
        assert_eq!(padded("字字字", 4, false), "字… ");
    }
}

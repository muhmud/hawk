//! A table that an entry gave, drawn from its rows as they are needed, so that a table
//! of millions of rows is drawn as quickly as one of ten.
//!
//! width    how many terminal columns a cell's text takes; see `grid`
//! sample   the rows a column's width is first worked out from, `SAMPLE` of them. A
//!          column widens when a wider cell is drawn.

use std::cell::RefCell;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::blocks::Blocks;
use crate::grid::Cell;
use crate::value::Value;

/// The rows whose cells set the widths of columns at first.
const SAMPLE: usize = 500;

/// The widest a column is drawn. A longer cell is cut, ending with `…`.
pub const WIDEST: usize = 48;

pub struct Table {
    names: Option<Vec<String>>,
    by_name: bool,
    rows: Blocks,
    count: usize,
    columns: usize,
    /// The width of each column, and whether it holds numbers only.
    widths: RefCell<Vec<usize>>,
    numbers: RefCell<Vec<bool>>,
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
            names,
            by_name,
            rows,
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
        let count = count.min(self.count.saturating_sub(start));
        let mut out = Vec::with_capacity(count);
        self.rows.visit(start, count, &mut |record| {
            let row: Vec<Cell> = (0..self.columns)
                .map(|column| {
                    let value = match (&self.names, self.by_name) {
                        (Some(names), true) => record.field(&names[column]).unwrap_or(Value::Null),
                        _ => record.get(column),
                    };
                    Cell::of(value)
                })
                .collect();
            out.push(row);
        });
        let (mut widths, mut numbers) = (self.widths.borrow_mut(), self.numbers.borrow_mut());
        for row in &out {
            for (column, cell) in row.iter().enumerate() {
                widths[column] = widths[column].max(cell.text.width().min(WIDEST));
                numbers[column] &= cell.number;
            }
        }
        out
    }

    /// The lines of the header and the rule under it, drawn from column `first`, to fit
    /// `room` terminal columns. Empty when the columns have no names.
    pub fn header(&self, first: usize, room: usize) -> Vec<Line<'static>> {
        let Some(names) = &self.names else {
            return Vec::new();
        };
        let widths = self.widths.borrow();
        let numbers = self.numbers.borrow();
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(Color::DarkGray);
        let mut header = Vec::new();
        let mut rule = Vec::new();
        let mut used = 0;
        for column in first..self.columns {
            let width = widths[column];
            if used > 0 {
                if used + 3 > room {
                    break;
                }
                header.push(Span::styled(" │ ", dim));
                rule.push(Span::styled("─┼─", dim));
                used += 3;
            }
            let width = width.min(room.saturating_sub(used));
            if width == 0 {
                break;
            }
            header.push(Span::styled(padded(&names[column], width, numbers[column]), bold));
            rule.push(Span::styled("─".repeat(width), dim));
            used += width;
        }
        vec![Line::from(header), Line::from(rule)]
    }

    /// The line of each row of `cells`, drawn from column `first` to fit `room`.
    pub fn lines(&self, cells: &[Vec<Cell>], first: usize, room: usize) -> Vec<Line<'static>> {
        let widths = self.widths.borrow();
        let numbers = self.numbers.borrow();
        let dim = Style::default().fg(Color::DarkGray);
        cells
            .iter()
            .map(|row| {
                let mut spans = Vec::new();
                let mut used = 0;
                for column in first..self.columns {
                    if used > 0 {
                        if used + 3 > room {
                            break;
                        }
                        spans.push(Span::styled(" │ ", dim));
                        used += 3;
                    }
                    let width = widths[column].min(room.saturating_sub(used));
                    if width == 0 {
                        break;
                    }
                    let cell = row.get(column).map_or("", |cell| cell.text.as_str());
                    spans.push(Span::raw(padded(cell, width, numbers[column])));
                    used += width;
                }
                Line::from(spans)
            })
            .collect()
    }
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

//! The pager: a table on the whole screen, with its header fixed, scrolled by rows and
//! columns. The REPL opens it on a table of its transcript, and `grid::Grid` on a
//! table too large for the terminal; see `show()`.
//!
//! search   text looked for in every cell, ignoring case, after `/`. It looks at
//!          `SEARCH_STEP` rows between frames, so the screen stays live.
//! copy     the rows shown (`y`) or the whole table (`Y`) as tab-separated text, put on
//!          the clipboard through the terminal (OSC 52)

pub mod table;

use std::io::{self, Write};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::{Frame, Terminal};
use unicode_width::UnicodeWidthStr;

pub use table::Table;

/// The most text copied to the clipboard at once; terminals refuse more.
const COPY_LIMIT: usize = 1 << 20;

/// The rows a search looks at between frames.
const SEARCH_STEP: usize = 50_000;

/// The rows a turn of the mouse wheel scrolls.
const WHEEL_LINES: usize = 3;

/// What the pager's keys leave to its owner.
#[derive(Debug, PartialEq)]
pub enum Done {
    Stay,
    Leave,
    /// Go to the table before or after, for `[` and `]`.
    Previous,
    Next,
}

/// The place in a table and the search of a pager.
#[derive(Default)]
pub struct Pager {
    /// The first row and column shown.
    row: usize,
    column: usize,
    /// What is typed after `/`, while it is typed.
    typing: Option<String>,
    /// The text searched for last, which `n` and `N` look for again.
    search: Option<String>,
    /// The row and column of the cell found last.
    found: Option<(usize, usize)>,
    searching: Option<Searching>,
    /// What the status line says until the next key, e.g. that rows were copied.
    message: Option<String>,
    /// Whether `[` and `]` go to other tables.
    others: bool,
}

/// A search of the table, going round from where it started.
struct Searching {
    down: bool,
    /// The row to look at next, and how many rows are left to look at.
    next: usize,
    left: usize,
}

/// The rows of `table` a screen of `height` lines shows at once.
fn page(table: &Table, height: usize) -> usize {
    height.saturating_sub(1 + table.frame_lines()).max(1)
}

impl Pager {
    /// A pager at the top left, for which `[` and `]` go to other tables if `others`,
    /// looking for `search` when `n` is pressed.
    pub fn new(others: bool, search: Option<String>) -> Pager {
        Pager {
            others,
            search,
            ..Pager::default()
        }
    }

    /// Takes the text searched for, to carry it to another table.
    pub fn take_search(&mut self) -> Option<String> {
        self.search.take()
    }

    pub fn note(&mut self, message: &str) {
        self.message = Some(message.to_string());
    }

    /// Acts on `key` for `table` on a screen of `height` lines.
    pub fn key(&mut self, key: KeyEvent, table: &Table, height: usize) -> Done {
        self.message = None;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.searching.is_some() && (key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('c'))) {
            self.searching = None;
            self.note("search stopped");
            return Done::Stay;
        }
        if let Some(typing) = &mut self.typing {
            match key.code {
                KeyCode::Esc => self.typing = None,
                KeyCode::Char('c') if control => self.typing = None,
                KeyCode::Backspace => {
                    if typing.pop().is_none() {
                        self.typing = None;
                    }
                }
                KeyCode::Enter => {
                    let text = self.typing.take().unwrap_or_default();
                    if !text.is_empty() {
                        self.search = Some(text);
                        self.found = None;
                    }
                    self.look(table, self.row, true);
                }
                KeyCode::Char(letter) if !control => typing.push(letter),
                _ => {}
            }
            return Done::Stay;
        }
        let page = page(table, height);
        let last = table.rows().saturating_sub(page);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Done::Leave,
            KeyCode::Char('c') if control => return Done::Leave,
            KeyCode::Down | KeyCode::Char('j') => self.row = (self.row + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.row = self.row.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') => self.row = (self.row + page).min(last),
            KeyCode::PageUp | KeyCode::Char('b') => self.row = self.row.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => self.row = 0,
            KeyCode::End | KeyCode::Char('G') => self.row = last,
            KeyCode::Right | KeyCode::Char('l') => {
                self.column = (self.column + 1).min(table.columns().saturating_sub(1))
            }
            KeyCode::Left | KeyCode::Char('h') => self.column = self.column.saturating_sub(1),
            KeyCode::Char('/') => self.typing = Some(String::new()),
            KeyCode::Char('n') | KeyCode::Char('N') => {
                let down = key.code == KeyCode::Char('n');
                let from = match (self.found, down) {
                    (Some((found, _)), true) => found + 1,
                    (Some((found, _)), false) => found + table.rows() - 1,
                    (None, _) => self.row,
                };
                self.look(table, from, down);
            }
            KeyCode::Char('y') => {
                let shown = (self.row + page).min(table.rows());
                let text = table.tsv(self.row, page);
                self.message = Some(copy(&text, &format!("rows {}–{}", count(self.row + 1), count(shown))));
            }
            KeyCode::Char('Y') => {
                let text = table.tsv(0, table.rows());
                self.message = Some(match text.len() > COPY_LIMIT {
                    true => format!(
                        "the table is {} as text, more than terminals take; y copies the rows shown",
                        bytes(text.len())
                    ),
                    false => copy(&text, "the table"),
                });
            }
            KeyCode::Char('[') if self.others => return Done::Previous,
            KeyCode::Char(']') if self.others => return Done::Next,
            _ => {}
        }
        Done::Stay
    }

    /// Scrolls for a turn of the mouse wheel, up or down.
    pub fn wheel(&mut self, up: bool, table: &Table, height: usize) {
        self.row = match up {
            true => self.row.saturating_sub(WHEEL_LINES),
            false => (self.row + WHEEL_LINES).min(table.rows().saturating_sub(page(table, height))),
        };
    }

    /// Starts a search of `table` from row `from` for the pager's text; see `step()`.
    fn look(&mut self, table: &Table, from: usize, down: bool) {
        if self.search.is_none() {
            self.note("/ searches");
            return;
        }
        let count = table.rows();
        self.searching = (count > 0).then(|| Searching {
            down,
            next: from % count.max(1),
            left: count,
        });
    }

    /// Looks at the next rows for the search, if one is running, and shows the cell it
    /// finds on a screen of `width` and `height`. Returns whether a search ran.
    pub fn step(&mut self, table: &Table, (width, height): (usize, usize)) -> bool {
        let Some(searching) = &mut self.searching else {
            return false;
        };
        let count = table.rows();
        let text = self.search.clone().unwrap_or_default().to_lowercase();
        let take = SEARCH_STEP.min(searching.left);
        let (start, end) = match searching.down {
            true => (searching.next, (searching.next + take).min(count)),
            false => ((searching.next + 1).saturating_sub(take), searching.next + 1),
        };
        let found = table.find(&text, start, end, searching.down);
        searching.left -= end - start;
        searching.next = match searching.down {
            true => end % count,
            false if start == 0 => count - 1,
            false => start - 1,
        };
        match found {
            Some((row, column)) => {
                self.searching = None;
                self.found = Some((row, column));
                let page = page(table, height);
                if row < self.row || row >= self.row + page {
                    self.row = row.saturating_sub(page / 3).min(count.saturating_sub(page));
                }
                if column < self.column || column >= self.column + table.columns_fitting(self.column, width) {
                    self.column = column;
                }
            }
            None if searching.left == 0 => {
                self.searching = None;
                self.found = None;
                let text = self.search.clone().unwrap_or_default();
                self.note(&format!("\"{text}\" is not in the table"));
            }
            None => {}
        }
        true
    }

    /// Draws `table` in `area`, with the status line at its bottom.
    pub fn draw(&self, frame: &mut Frame, area: Rect, table: &Table) {
        let (row, column) = (self.row, self.column);
        let width = area.width as usize;
        let mut lines = table.header(column, width);
        let page = page(table, area.height as usize);
        let cells = table.cells(row, page);
        lines.extend(table.lines(&cells, column, width, self.search.as_deref()));
        lines.extend(table.footer(column, width));
        let body = Rect {
            height: area.height.saturating_sub(1),
            ..area
        };
        frame.render_widget(Paragraph::new(lines), body);
        let last = (row + page).min(table.rows());
        let others = if self.others { " · [ ] tables" } else { "" };
        let status = match (&self.typing, &self.message) {
            (Some(typing), _) => format!(" /{typing}"),
            _ if self.searching.is_some() => format!(
                " searching for \"{}\" · {} rows left · Esc stops",
                self.search.as_deref().unwrap_or_default(),
                count(self.searching.as_ref().map_or(0, |searching| searching.left))
            ),
            (None, Some(message)) => format!(" {message}"),
            (None, None) => format!(
                " rows {}–{} of {} · column {} of {} · / search · y copy rows · Y copy all{others} · q leaves",
                count((row + 1).min(table.rows())),
                count(last),
                count(table.rows()),
                column + 1,
                table.columns()
            ),
        };
        let status_area = Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        };
        frame.render_widget(
            Paragraph::new(Line::styled(status, Style::default().fg(Color::Black).bg(Color::Cyan))),
            status_area,
        );
        if let Some(typing) = &self.typing {
            frame.set_cursor_position((status_area.x + 2 + typing.width() as u16, status_area.y));
        }
    }
}

/// Shows `table` in the pager on the whole terminal until the user leaves it. Keys
/// come from the terminal, even when standard input is a pipe.
pub fn show(table: Table) -> Result<()> {
    terminal::enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen)?;
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        previous(info);
    }));
    let result = run(&table);
    restore();
    let _ = std::panic::take_hook();
    result
}

fn restore() {
    let mut out = io::stdout();
    let _ = execute!(out, LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    let _ = out.flush();
}

fn run(table: &Table) -> Result<()> {
    let mut screen = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut pager = Pager::default();
    let mut size = (0, 0);
    loop {
        screen.draw(|frame| {
            let area = frame.area();
            size = (area.width as usize, area.height as usize);
            pager.draw(frame, area, table);
        })?;
        let searching = pager.step(table, size);
        let wait = if searching { 0 } else { 250 };
        if event::poll(Duration::from_millis(wait))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Release && pager.key(key, table, size.1) == Done::Leave {
                    return Ok(());
                }
            }
        }
    }
}

/// Puts `text` on the clipboard through the terminal (OSC 52), and says so as `what`.
fn copy(text: &str, what: &str) -> String {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = io::stdout();
    match write!(out, "\x1b]52;c;{encoded}\x07").and_then(|_| out.flush()) {
        Ok(()) => format!("copied {what} as tab-separated text"),
        Err(error) => format!("cannot copy: {error}"),
    }
}

/// `number` with commas between thousands, e.g. `2,000,000`.
pub fn count(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (place, digit) in digits.chars().enumerate() {
        if place > 0 && (digits.len() - place).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `bytes` in KB, MB or GB, or `no limit` for `usize::MAX`.
pub fn bytes(bytes: usize) -> String {
    match bytes {
        usize::MAX => "no limit".to_string(),
        bytes if bytes >= 1 << 30 => format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64),
        bytes if bytes >= 1 << 20 => format!("{} MB", bytes >> 20),
        bytes => format!("{} KB", bytes >> 10),
    }
}

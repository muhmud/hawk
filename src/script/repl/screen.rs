//! The full-screen REPL: a transcript of entries and what they gave, the entry being
//! typed at the bottom, and a status line. It runs on a thread of its own, so that it
//! stays live while the program's thread runs an entry.
//!
//! transcript   the entries run so far and their results, newest at the bottom. It is
//!              scrolled with PageUp and PageDown.
//! ghost        the rest of the newest entry in the history that starts with what is
//!              typed, shown dimmed after the cursor. Right or End takes it.
//! vi           vi keys for the entry, with a normal and an insert mode; see `vi.rs`
//! pager        a table shown on the whole screen, with its header fixed, scrolled by
//!              rows and columns; Ctrl-X opens it on the last table. `/` searches it,
//!              `y` copies rows through the terminal (OSC 52), `[` and `]` go to
//!              other tables.
//!
//! NOTE: the screen thread holds a Lua state of its own only to tell whether an entry
//! is whole Lua, so that Enter runs it or starts a new line.

use std::collections::HashSet;
use std::io::{self, Stdout, Write};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::cursor::SetCursorStyle;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event as Key, KeyCode,
    KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::history::History;
use super::input::Input;
use super::signatures;
use super::syntax::{self, Kind};
use super::vi::{self, Vi};
use super::view::Table;
use super::{Event, Request};
use crate::io::Shown;

/// The most text copied to the clipboard at once; terminals refuse more.
const COPY_LIMIT: usize = 1 << 20;

/// The rows of a table shown in the transcript. Ctrl-X shows the rest.
const INLINE: usize = 15;

/// The most lines the input grows to before it scrolls.
const INPUT_LINES: usize = 10;

/// The background of an entry in the transcript.
const ENTRY: Color = Color::Rgb(55, 55, 55);

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

type Screen = Terminal<CrosstermBackend<Stdout>>;

/// One thing in the transcript.
enum Item {
    Entry(String),
    /// Text an entry wrote, as lines, the last of which may not have ended yet.
    Text(Vec<String>),
    Table(Box<Table>),
    Error(String),
    Note(String),
}

/// The choices Tab offered, while they are shown.
struct Menu {
    choices: Vec<String>,
    /// The choice in the input, if Tab has gone to one.
    chosen: Option<usize>,
    /// What stands in the input in place of the word, which the next choice replaces.
    shown: String,
}

/// The pager, on the table at an index of the transcript.
#[derive(Default)]
struct Pager {
    item: usize,
    /// The first row and column shown.
    row: usize,
    column: usize,
    /// What is typed after `/`, while it is typed.
    typing: Option<String>,
    /// The text searched for last, which `n` and `N` look for again.
    search: Option<String>,
    /// The row and column of the cell found last.
    found: Option<(usize, usize)>,
    /// The search running, which looks at some rows between frames.
    searching: Option<Searching>,
    /// What the status line says until the next key, e.g. that rows were copied.
    message: Option<String>,
}

/// A search of the pager's table, going round from where it started.
struct Searching {
    down: bool,
    /// The row to look at next, and how many rows are left to look at.
    next: usize,
    left: usize,
}

/// The rows a search looks at between frames.
const SEARCH_STEP: usize = 50_000;

/// What the keys work on.
enum Mode {
    Typing,
    Paging(Pager),
    /// A search of the history, with what is typed and which match is chosen.
    Searching {
        query: String,
        chosen: usize,
    },
}

struct App {
    items: Vec<Item>,
    /// Whether text from the entry running goes on the last item.
    open_text: bool,
    input: Input,
    history: History,
    /// How many lines the transcript is scrolled up from its bottom.
    scroll: usize,
    /// When the entry running started.
    running: Option<Instant>,
    cancelling: bool,
    /// How long the last entry took.
    took: Option<Duration>,
    /// The bytes snapshots hold, and the budget.
    held: (usize, usize),
    /// The format `.format` chose; tables when none is.
    format: Option<&'static str>,
    mode: Mode,
    menu: Option<Menu>,
    /// The number of the last request for choices, and the text before the cursor then.
    asked: Option<(u64, String)>,
    asking: u64,
    vi: Vi,
    /// Whether the mouse is captured for the wheel, which `.mouse` turns on. Text cannot
    /// be selected with it then, without Shift.
    mouse: bool,
    /// The cursor's shape as last set, block in normal mode and a bar otherwise.
    block_cursor: bool,
    checker: mlua::Lua,
    /// The names of hawk's functions and methods, for colouring them.
    hawk: HashSet<String>,
    quit: bool,
    /// The height of the transcript and the width of the screen when last drawn.
    height: usize,
    width: usize,
}

/// Runs the screen until the user leaves. `requests` takes the entries to run, and
/// `events` gives what they did.
pub fn run(requests: Sender<Request>, events: Receiver<Event>) -> Result<()> {
    let mut screen = enter()?;
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        leave();
        previous(info);
    }));
    let mut app = App {
        items: Vec::new(),
        open_text: false,
        input: Input::new(),
        history: History::load(),
        scroll: 0,
        running: None,
        cancelling: false,
        took: None,
        held: crate::blocks::held(),
        format: None,
        mode: Mode::Typing,
        menu: None,
        asked: None,
        asking: 0,
        vi: Vi::new(Vi::wanted()),
        mouse: false,
        block_cursor: false,
        checker: mlua::Lua::new(),
        hawk: HashSet::new(),
        quit: false,
        height: 0,
        width: 0,
    };
    let result = app.run(&mut screen, &requests, &events);
    leave();
    let _ = std::panic::take_hook();
    result
}

fn enter() -> Result<Screen> {
    terminal::enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
    // A terminal can turn the wheel into Up and Down on this screen (mode 1007), which
    // would go through the history. The wheel scrolls only after `.mouse`.
    write!(out, "\x1b[?1007l")?;
    if terminal::supports_keyboard_enhancement().unwrap_or(false) {
        execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(Terminal::new(CrosstermBackend::new(out))?)
}

fn leave() {
    let mut out = io::stdout();
    let _ = execute!(out, SetCursorStyle::DefaultUserShape);
    if terminal::supports_keyboard_enhancement().unwrap_or(false) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableMouseCapture, DisableBracketedPaste, LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    let _ = out.flush();
}

impl App {
    fn run(&mut self, screen: &mut Screen, requests: &Sender<Request>, events: &Receiver<Event>) -> Result<()> {
        let mut dirty = true;
        while !self.quit {
            while let Ok(event) = events.try_recv() {
                self.receive(event);
                dirty = true;
            }
            if dirty || self.running.is_some() {
                screen.draw(|frame| self.draw(frame))?;
                dirty = false;
                let block = self.vi.on && self.vi.normal && matches!(self.mode, Mode::Typing);
                if block != self.block_cursor {
                    self.block_cursor = block;
                    let shape = if block {
                        SetCursorStyle::SteadyBlock
                    } else {
                        SetCursorStyle::SteadyBar
                    };
                    execute!(io::stdout(), shape)?;
                }
            }
            let searching = self.search_step();
            dirty |= searching;
            let wait = if searching { 0 } else { 50 };
            if event::poll(Duration::from_millis(wait))? {
                match event::read()? {
                    Key::Key(key) if key.kind != KeyEventKind::Release => self.key(key, screen, requests)?,
                    Key::Mouse(mouse) => self.wheel(mouse.kind),
                    Key::Paste(text) => {
                        self.history.stop();
                        self.input.insert_str(&text.replace("\r\n", "\n"));
                    }
                    _ => {}
                }
                dirty = true;
            }
        }
        Ok(())
    }

    fn receive(&mut self, event: Event) {
        match event {
            Event::Names(names) => self.hawk = names.into_iter().collect(),
            Event::Choices(choices, number) => {
                if self
                    .asked
                    .as_ref()
                    .is_some_and(|(asked, before)| *asked == number && *before == self.input.before())
                {
                    self.offer(choices.word, choices.choices);
                }
                self.asked = None;
            }
            Event::Shown(Shown::Text(text)) => {
                if !self.open_text {
                    self.items.push(Item::Text(vec![String::new()]));
                    self.open_text = true;
                }
                if let Some(Item::Text(lines)) = self.items.last_mut() {
                    let mut parts = text.split('\n');
                    if let (Some(first), Some(last)) = (parts.next(), lines.last_mut()) {
                        last.push_str(first);
                    }
                    lines.extend(parts.map(str::to_string));
                }
            }
            Event::Shown(Shown::Table { names, by_name, rows }) => {
                self.close_text();
                self.items.push(Item::Table(Box::new(Table::new(names, by_name, rows))));
            }
            Event::Error(error) => {
                self.close_text();
                self.items.push(Item::Error(error));
            }
            Event::Done {
                took,
                quit,
                held,
                format,
            } => {
                self.format = format;
                self.close_text();
                self.running = None;
                self.cancelling = false;
                self.took = Some(took);
                self.held = held;
                self.quit |= quit;
            }
        }
    }

    /// Ends the text of the entry running, dropping a last line that is empty.
    fn close_text(&mut self) {
        if self.open_text {
            if let Some(Item::Text(lines)) = self.items.last_mut() {
                if lines.last().is_some_and(String::is_empty) {
                    lines.pop();
                }
            }
        }
        self.open_text = false;
    }

    fn key(&mut self, key: KeyEvent, screen: &mut Screen, requests: &Sender<Request>) -> Result<()> {
        match self.mode {
            Mode::Paging(_) => self.page(key),
            Mode::Searching { .. } => self.search(key),
            Mode::Typing => self.type_key(key, screen, requests)?,
        }
        Ok(())
    }

    fn type_key(&mut self, key: KeyEvent, screen: &mut Screen, requests: &Sender<Request>) -> Result<()> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if self.menu.is_some() {
            match key.code {
                KeyCode::Tab | KeyCode::Down => {
                    self.choose(1);
                    return Ok(());
                }
                KeyCode::BackTab | KeyCode::Up => {
                    self.choose(-1);
                    return Ok(());
                }
                KeyCode::Enter if self.menu.as_ref().is_some_and(|menu| menu.chosen.is_some()) => {
                    self.menu = None;
                    return Ok(());
                }
                KeyCode::Esc => {
                    self.menu = None;
                    return Ok(());
                }
                _ => self.menu = None,
            }
        }
        if self.vi.on && self.vi.normal {
            // `l`, Right or `$` on the last character takes the ghost text, as Right does
            // in insert mode.
            let takes = matches!(key.code, KeyCode::Char('l' | '$') | KeyCode::Right) && !control && !alt;
            if takes && self.vi.pending().is_empty() {
                if let Some(ghost) = self.ghost() {
                    self.input.end();
                    self.input.insert_str(&ghost);
                    self.input.left();
                    return Ok(());
                }
            }
            let older = !matches!(key.code, KeyCode::Up | KeyCode::Char('k' | 'j') | KeyCode::Down);
            if older {
                self.history.stop();
            }
            match self.vi.key(key, &mut self.input) {
                vi::Outcome::Done => return Ok(()),
                vi::Outcome::Submit => {
                    self.submit(requests);
                    return Ok(());
                }
                vi::Outcome::Older => {
                    if let Some(older) = self.history.older(&self.input.text()) {
                        self.input.set_at(&older, 0);
                    }
                    return Ok(());
                }
                vi::Outcome::Newer => {
                    if let Some(newer) = self.history.newer(&self.input.text()) {
                        self.input.set_at(&newer, 0);
                    }
                    return Ok(());
                }
                vi::Outcome::Pass => {}
            }
        }
        if self.vi.on && !self.vi.normal && key.code == KeyCode::Esc {
            self.vi.escape(&mut self.input);
            return Ok(());
        }
        if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
            self.history.stop();
        }
        match key.code {
            KeyCode::Char('c') if control => {
                if self.running.is_some() {
                    crate::io::cancel(true);
                    self.cancelling = true;
                } else if !self.input.is_empty() {
                    self.input.clear();
                    self.vi.start();
                } else {
                    self.note("Ctrl-D leaves");
                }
            }
            KeyCode::Char('d') if control => match self.input.is_empty() {
                true => self.quit = true,
                false => self.input.delete(),
            },
            KeyCode::Char('e') if control => self.edit(screen)?,
            KeyCode::Char('l') if control => {
                self.items.clear();
                self.scroll = 0;
            }
            KeyCode::Char('x') if control => self.open_pager(),
            KeyCode::Char('r') if control => {
                self.mode = Mode::Searching {
                    query: String::new(),
                    chosen: 0,
                }
            }
            KeyCode::Char('a') if control => self.input.home(),
            KeyCode::Char('u') if control => self.input.kill_start(),
            KeyCode::Char('k') if control => self.input.kill_end(),
            KeyCode::Char('w') if control => self.input.delete_word(),
            KeyCode::Char('j') if control => self.input.newline(),
            KeyCode::Char('b') if alt => self.input.word_left(),
            KeyCode::Char('f') if alt => self.input.word_right(),
            KeyCode::Char(letter) if !control => self.input.insert(letter),
            KeyCode::Enter if alt || shift => self.input.newline(),
            KeyCode::Enter => self.submit(requests),
            KeyCode::Tab => self.complete(requests),
            KeyCode::Backspace if alt || control => self.input.delete_word(),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left if alt || control => self.input.word_left(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right if alt || control => match self.ghost() {
                Some(ghost) if self.input.at_end() => {
                    let word = next_word(&ghost);
                    self.input.insert_str(&word);
                }
                _ => self.input.word_right(),
            },
            KeyCode::Right | KeyCode::End if self.input.at_end() => {
                if let Some(ghost) = self.ghost() {
                    self.input.insert_str(&ghost);
                }
            }
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Up => {
                if !self.input.up() {
                    if let Some(older) = self.history.older(&self.input.text()) {
                        self.input.set(&older);
                    }
                }
            }
            KeyCode::Down => {
                if !self.input.down() {
                    if let Some(newer) = self.history.newer(&self.input.text()) {
                        self.input.set(&newer);
                    }
                }
            }
            KeyCode::PageUp => self.scroll += (self.height / 2).max(1),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub((self.height / 2).max(1)),
            _ => {}
        }
        Ok(())
    }

    /// Scrolls the transcript, or the pager, by a few lines for a turn of the wheel.
    fn wheel(&mut self, kind: MouseEventKind) {
        const LINES: usize = 3;
        let up = match kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            _ => return,
        };
        let height = self.height;
        match &mut self.mode {
            Mode::Paging(pager) => {
                let Some(Item::Table(table)) = self.items.get(pager.item) else {
                    return;
                };
                let page = height.saturating_sub(1 + table.frame_lines()).max(1);
                pager.row = match up {
                    true => pager.row.saturating_sub(LINES),
                    false => (pager.row + LINES).min(table.rows().saturating_sub(page)),
                };
            }
            _ => match up {
                true => self.scroll += LINES,
                false => self.scroll = self.scroll.saturating_sub(LINES),
            },
        }
    }

    /// Looks at the next rows for the pager's search, if one is running, and shows the
    /// cell it finds. Returns whether a search ran.
    fn search_step(&mut self) -> bool {
        let (height, width) = (self.height, self.width);
        let Mode::Paging(pager) = &mut self.mode else {
            return false;
        };
        let (Some(searching), Some(Item::Table(table))) = (&mut pager.searching, self.items.get(pager.item)) else {
            return false;
        };
        let count = table.rows();
        let text = pager.search.clone().unwrap_or_default().to_lowercase();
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
                pager.searching = None;
                pager.found = Some((row, column));
                let page = height.saturating_sub(1 + table.frame_lines()).max(1);
                if row < pager.row || row >= pager.row + page {
                    pager.row = row.saturating_sub(page / 3).min(count.saturating_sub(page));
                }
                if column < pager.column || column >= pager.column + table.columns_fitting(pager.column, width) {
                    pager.column = column;
                }
            }
            None if searching.left == 0 => {
                pager.searching = None;
                pager.found = None;
                pager.message = Some(format!(
                    "\"{}\" is not in the table",
                    pager.search.as_deref().unwrap_or_default()
                ));
            }
            None => {}
        }
        true
    }

    /// Asks for the choices for the word before the cursor, or indents at the start of
    /// a line.
    fn complete(&mut self, requests: &Sender<Request>) {
        let before = self.input.before();
        if before.rsplit('\n').next().unwrap_or_default().trim().is_empty() {
            self.input.insert_str("  ");
            return;
        }
        self.asking += 1;
        self.asked = Some((self.asking, before.clone()));
        if requests.send(Request::Complete(before, self.asking)).is_err() {
            self.quit = true;
        }
    }

    /// Takes the one choice, or the start all choices share and shows them all.
    fn offer(&mut self, word: String, choices: Vec<String>) {
        match choices.len() {
            0 => {}
            1 => self.input.insert_str(&choices[0][word.len()..]),
            _ => {
                let shared = choices.iter().skip(1).fold(choices[0].clone(), |shared, choice| {
                    shared
                        .chars()
                        .zip(choice.chars())
                        .take_while(|(a, b)| a == b)
                        .map(|(letter, _)| letter)
                        .collect()
                });
                if shared.len() > word.len() {
                    self.input.insert_str(&shared[word.len()..]);
                }
                self.menu = Some(Menu {
                    choices,
                    chosen: None,
                    shown: if shared.len() > word.len() { shared } else { word },
                });
            }
        }
    }

    /// Puts the next choice, or the one before, in place of the word.
    fn choose(&mut self, step: isize) {
        let Some(menu) = &mut self.menu else {
            return;
        };
        let count = menu.choices.len() as isize;
        let chosen = match menu.chosen {
            None if step > 0 => 0,
            None => count - 1,
            Some(chosen) => (chosen as isize + step).rem_euclid(count),
        } as usize;
        for _ in 0..menu.shown.chars().count() {
            self.input.backspace();
        }
        menu.shown = menu.choices[chosen].clone();
        menu.chosen = Some(chosen);
        self.input.insert_str(&menu.shown);
    }

    /// The ghost text, when the cursor is at the end of what is typed.
    /// In vi's normal mode the cursor stands on the last character, which counts as the
    /// end.
    fn ghost(&self) -> Option<String> {
        let on_last = self.vi.on && self.vi.normal && self.input.offset() + 1 >= self.input.text().chars().count();
        match self.input.at_end() || on_last {
            true => self.history.suggest(&self.input.text()).map(str::to_string),
            false => None,
        }
    }

    fn note(&mut self, note: &str) {
        self.close_text();
        self.items.push(Item::Note(note.to_string()));
        self.scroll = 0;
    }

    /// Runs the entry if it is whole, and otherwise starts a new line.
    fn submit(&mut self, requests: &Sender<Request>) {
        let text = self.input.text();
        if text.trim().is_empty() {
            return;
        }
        if text.trim() == ".mouse" {
            self.mouse = !self.mouse;
            self.input.clear();
            let note = match self.mouse {
                true => execute!(io::stdout(), EnableMouseCapture)
                    .map(|_| "the mouse wheel scrolls; hold Shift to select text")
                    .unwrap_or("cannot take the mouse"),
                false => execute!(io::stdout(), DisableMouseCapture)
                    .map(|_| "the mouse selects text; PageUp and PageDown scroll")
                    .unwrap_or("cannot let the mouse go"),
            };
            self.note(note);
            return;
        }
        if text.trim() == ".vi" {
            self.vi = Vi::new(!self.vi.on);
            self.input.clear();
            let note = match self.vi.on {
                true => "vi keys on: Esc for normal mode; `set editing-mode vi` in ~/.inputrc keeps them on",
                false => "vi keys off",
            };
            self.note(note);
            return;
        }
        if !text.trim_start().starts_with('.') && !self.whole(&text) {
            self.input.newline();
            return;
        }
        if self.running.is_some() {
            self.note("an entry is running; Ctrl-C stops it");
            return;
        }
        let entry = text.trim_end().to_string();
        self.history.add(&entry);
        self.close_text();
        self.items.push(Item::Entry(entry.clone()));
        self.input.clear();
        self.vi.start();
        self.scroll = 0;
        self.running = Some(Instant::now());
        if requests.send(Request::Run(entry)).is_err() {
            self.quit = true;
        }
    }

    /// Whether `text` is whole Lua, as the program's thread compiles an entry: either as
    /// an expression or as statements.
    fn whole(&self, text: &str) -> bool {
        let load = |text: &str| self.checker.load(text).set_name("=entry").into_function();
        if load(&format!("return {text}")).is_ok() {
            return true;
        }
        !matches!(
            load(text),
            Err(mlua::Error::SyntaxError {
                incomplete_input: true,
                ..
            })
        )
    }

    /// Edits the entry in `$VISUAL` or `$EDITOR`, in a file of its own, and takes the
    /// file back as the entry.
    fn edit(&mut self, screen: &mut Screen) -> Result<()> {
        let path = std::env::temp_dir().join(format!("hawk-entry-{}.lua", std::process::id()));
        std::fs::write(&path, self.input.text() + "\n")?;
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "vi".to_string());
        leave();
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("sh")
            .arg(&path)
            .status();
        *screen = enter()?;
        screen.clear()?;
        match status {
            Ok(status) if status.success() => {
                let text = std::fs::read_to_string(&path)?;
                self.input.set(text.trim_end_matches('\n'));
            }
            Ok(status) => self.note(&format!("{editor} ended with {status}; the entry is unchanged")),
            Err(error) => self.note(&format!("cannot run {editor}: {error}")),
        }
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    fn open_pager(&mut self) {
        match self.items.iter().rposition(|item| matches!(item, Item::Table(_))) {
            Some(item) => {
                self.mode = Mode::Paging(Pager {
                    item,
                    ..Pager::default()
                })
            }
            None => self.note("no table to page"),
        }
    }

    fn page(&mut self, key: KeyEvent) {
        let height = self.height;
        let tables: Vec<usize> = (self.items.iter().enumerate())
            .filter(|(_, item)| matches!(item, Item::Table(_)))
            .map(|(place, _)| place)
            .collect();
        let Mode::Paging(pager) = &mut self.mode else {
            return;
        };
        let Some(Item::Table(table)) = self.items.get(pager.item) else {
            self.mode = Mode::Typing;
            return;
        };
        pager.message = None;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if pager.searching.is_some() && (key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('c'))) {
            pager.searching = None;
            pager.message = Some("search stopped".to_string());
            return;
        }
        if let Some(typing) = &mut pager.typing {
            match key.code {
                KeyCode::Esc => pager.typing = None,
                KeyCode::Char('c') if control => pager.typing = None,
                KeyCode::Backspace => {
                    if typing.pop().is_none() {
                        pager.typing = None;
                    }
                }
                KeyCode::Enter => {
                    let text = pager.typing.take().unwrap_or_default();
                    if !text.is_empty() {
                        pager.search = Some(text);
                        pager.found = None;
                    }
                    look(pager, table, pager.row, true);
                }
                KeyCode::Char(letter) if !control => typing.push(letter),
                _ => {}
            }
            return;
        }
        let page = height.saturating_sub(1 + table.frame_lines()).max(1);
        let last = table.rows().saturating_sub(page);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.mode = Mode::Typing,
            KeyCode::Char('c') if control => self.mode = Mode::Typing,
            KeyCode::Down | KeyCode::Char('j') => pager.row = (pager.row + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => pager.row = pager.row.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') => pager.row = (pager.row + page).min(last),
            KeyCode::PageUp | KeyCode::Char('b') => pager.row = pager.row.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => pager.row = 0,
            KeyCode::End | KeyCode::Char('G') => pager.row = last,
            KeyCode::Right | KeyCode::Char('l') => {
                pager.column = (pager.column + 1).min(table.columns().saturating_sub(1))
            }
            KeyCode::Left | KeyCode::Char('h') => pager.column = pager.column.saturating_sub(1),
            KeyCode::Char('/') => pager.typing = Some(String::new()),
            KeyCode::Char('n') | KeyCode::Char('N') => {
                let down = key.code == KeyCode::Char('n');
                let from = match (pager.found, down) {
                    (Some((found, _)), true) => found + 1,
                    (Some((found, _)), false) => found + table.rows() - 1,
                    (None, _) => pager.row,
                };
                look(pager, table, from, down);
            }
            KeyCode::Char('y') => {
                let shown = (pager.row + page).min(table.rows());
                let text = table.tsv(pager.row, page);
                pager.message = Some(copy(&text, &format!("rows {}–{}", count(pager.row + 1), count(shown))));
            }
            KeyCode::Char('Y') => {
                let text = table.tsv(0, table.rows());
                pager.message = Some(match text.len() > COPY_LIMIT {
                    true => format!(
                        "the table is {} as text, more than terminals take; y copies the rows shown",
                        bytes(text.len())
                    ),
                    false => copy(&text, "the table"),
                });
            }
            KeyCode::Char('[') | KeyCode::Char(']') => {
                let next = match key.code {
                    KeyCode::Char('[') => tables.iter().rev().find(|place| **place < pager.item),
                    _ => tables.iter().find(|place| **place > pager.item),
                };
                match next {
                    Some(item) => {
                        *pager = Pager {
                            item: *item,
                            search: pager.search.take(),
                            ..Pager::default()
                        }
                    }
                    None => pager.message = Some("no other table that way".to_string()),
                }
            }
            _ => {}
        }
    }

    fn search(&mut self, key: KeyEvent) {
        let Mode::Searching { query, chosen } = &mut self.mode else {
            return;
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.mode = Mode::Typing,
            KeyCode::Char('c' | 'g') if control => self.mode = Mode::Typing,
            KeyCode::Enter => {
                if let Some(found) = self.history.search(query).get(*chosen) {
                    self.input.set(found);
                }
                self.mode = Mode::Typing;
            }
            KeyCode::Up => *chosen += 1,
            KeyCode::Char('r') if control => *chosen += 1,
            KeyCode::Down => *chosen = chosen.saturating_sub(1),
            KeyCode::Backspace => {
                query.pop();
                *chosen = 0;
            }
            KeyCode::Char(letter) if !control => {
                query.push(letter);
                *chosen = 0;
            }
            _ => {}
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.width = area.width as usize;
        if let Mode::Paging(pager) = &self.mode {
            if let Some(Item::Table(table)) = self.items.get(pager.item) {
                self.height = area.height as usize;
                draw_pager(frame, area, table, pager);
                return;
            }
        }
        let width = area.width.saturating_sub(4).max(1) as usize;
        let shown = self.input.lines().len().min(INPUT_LINES);
        let [transcript, input, status] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(shown as u16 + 2),
            Constraint::Length(1),
        ])
        .areas(area);
        self.height = transcript.height as usize;
        self.draw_transcript(frame, transcript);
        self.draw_input(frame, input, width);
        self.draw_status(frame, status);
        if let Mode::Searching { query, chosen } = &self.mode {
            draw_search(frame, transcript, &self.history.search(query), query, *chosen);
        }
        if let Some(menu) = &self.menu {
            draw_menu(frame, transcript, menu);
        }
    }

    fn draw_transcript(&mut self, frame: &mut Frame, area: Rect) {
        let width = area.width as usize;
        let heights: Vec<usize> = self.items.iter().map(|item| height(item, width)).collect();
        let total: usize = heights.iter().sum();
        let room = area.height as usize;
        self.scroll = self.scroll.min(total.saturating_sub(room));
        let bottom = total - self.scroll;
        let top = bottom.saturating_sub(room);
        let mut lines = Vec::with_capacity(room);
        let mut start = 0;
        for (item, height) in self.items.iter().zip(&heights) {
            let end = start + height;
            if end > top && start < bottom {
                let from = top.saturating_sub(start);
                let to = (bottom - start).min(*height);
                lines.extend(render(item, from, to, width));
            }
            start = end;
            if start >= bottom {
                break;
            }
        }
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_input(&self, frame: &mut Frame, area: Rect, width: usize) {
        let border = match self.running {
            Some(_) => Color::DarkGray,
            None => Color::Cyan,
        };
        let before = self.input.before();
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border));
        if let Some((name, _)) = signatures::call(&before) {
            let signature = signatures::of(name).unwrap_or_default();
            block = block.title_bottom(Line::styled(
                match signature.starts_with('{') {
                    true => format!(" {name} {signature} "),
                    false => format!(" {name}{signature} "),
                },
                Style::default().fg(Color::Gray),
            ));
        }
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let lines = self.input.lines();
        let (row, column) = self.input.cursor();
        let first = row.saturating_sub(INPUT_LINES - 1);
        let pieces = syntax::pieces(lines, &self.hawk);
        let ghost = self.ghost();
        // A signature follows the cursor when there is no ghost from the history.
        let at_line_end = column == lines[row].chars().count();
        let hint = match (&ghost, at_line_end) {
            (None, true) => signatures::ghost(&before),
            _ => None,
        };
        let mut shown = Vec::new();
        for (place, line) in lines.iter().enumerate().skip(first).take(INPUT_LINES) {
            let prompt = if place == 0 { "› " } else { "  " };
            let mut spans = vec![Span::styled(prompt, Style::default().fg(Color::Cyan))];
            let letters: Vec<char> = line.chars().collect();
            for (start, end, kind) in &pieces[place] {
                let text: String = letters[*start..*end].iter().collect();
                spans.push(Span::styled(text, colour(*kind)));
            }
            if place == row {
                if let Some(hint) = &hint {
                    spans.push(Span::styled(
                        hint.clone(),
                        Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
                    ));
                }
            }
            if place + 1 == lines.len() {
                if let Some(ghost) = &ghost {
                    let mut ghost_lines = ghost.split('\n');
                    let first_line = ghost_lines.next().unwrap_or_default();
                    let more = if ghost_lines.next().is_some() { " …" } else { "" };
                    spans.push(Span::styled(
                        format!("{first_line}{more}"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
            }
            shown.push(Line::from(spans));
        }
        frame.render_widget(Paragraph::new(shown), inner);
        let line = &lines[row];
        let x: usize = line
            .chars()
            .take(column)
            .map(|letter| letter.width().unwrap_or(0))
            .sum();
        let x = (x + 2).min(width + 1);
        frame.set_cursor_position((inner.x + x as u16, inner.y + (row - first) as u16));
    }

    fn draw_status(&self, frame: &mut Frame, area: Rect) {
        let dim = Style::default().fg(Color::DarkGray);
        let left = match self.running {
            Some(started) => {
                let tick = (started.elapsed().as_millis() / 80) as usize % SPINNER.len();
                let what = if self.cancelling { "stopping" } else { "running" };
                Span::styled(
                    format!(
                        " {} {what} {:.1} s · Ctrl-C stops",
                        SPINNER[tick],
                        started.elapsed().as_secs_f64()
                    ),
                    Style::default().fg(Color::Yellow),
                )
            }
            None => Span::styled(
                match self.took {
                    Some(took) => format!(" took {}", seconds(took)),
                    None => " ready".to_string(),
                },
                dim,
            ),
        };
        let left = match (self.vi.on, self.vi.normal) {
            (false, _) => left,
            (true, normal) => {
                let mode = if normal { "NORMAL" } else { "INSERT" };
                let mut text = format!(" {mode} {}", self.vi.pending());
                text.push_str(&left.content);
                Span::styled(text, left.style)
            }
        };
        let (held, budget) = self.held;
        // Hints are left out from the last while the line is too long.
        let mut hints = vec!["Shift-Enter new line", "Ctrl-R search", "Ctrl-E editor", "Ctrl-X page"];
        let right = loop {
            let format = self.format.unwrap_or("table");
            let mut right = format!("{format} · snapshots {} of {}", bytes(held), bytes(budget));
            for hint in &hints {
                right.push_str(" · ");
                right.push_str(hint);
            }
            right.push(' ');
            if hints.is_empty() || left.content.width() + right.width() < area.width as usize {
                break right;
            }
            hints.pop();
        };
        let room = (area.width as usize).saturating_sub(left.content.width() + right.width());
        let line = Line::from(vec![left, Span::raw(" ".repeat(room)), Span::styled(right, dim)]);
        frame.render_widget(Paragraph::new(line), area);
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

fn colour(kind: Kind) -> Style {
    match kind {
        Kind::Plain => Style::default(),
        Kind::Keyword => Style::default().fg(Color::Magenta),
        Kind::Hawk => Style::default().fg(Color::Blue),
        Kind::Text => Style::default().fg(Color::Green),
        Kind::Number => Style::default().fg(Color::Yellow),
        Kind::Comment => Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
    }
}

/// The text up to and including the next word of `text`, for Alt-Right on ghost text.
fn next_word(text: &str) -> String {
    let mut taken = String::new();
    let mut seen = false;
    for letter in text.chars() {
        let wordy = letter.is_alphanumeric() || letter == '_';
        if seen && !wordy {
            break;
        }
        seen |= wordy;
        taken.push(letter);
    }
    taken
}

fn seconds(took: Duration) -> String {
    match took.as_secs_f64() {
        seconds if seconds < 1.0 => format!("{} ms", took.as_millis()),
        seconds => format!("{seconds:.2} s"),
    }
}

fn bytes(bytes: usize) -> String {
    match bytes {
        usize::MAX => "no limit".to_string(),
        bytes if bytes >= 1 << 30 => format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64),
        bytes if bytes >= 1 << 20 => format!("{} MB", bytes >> 20),
        bytes => format!("{} KB", bytes >> 10),
    }
}

/// `text` cut into lines of at most `width` terminal columns.
fn wrapped(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let mut current = String::new();
        let mut used = 0;
        for letter in line.chars() {
            let letter_width = letter.width().unwrap_or(0);
            if used + letter_width > width && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            current.push(letter);
            used += letter_width;
        }
        lines.push(current);
    }
    lines
}

/// The number of lines `item` takes in the transcript.
fn height(item: &Item, width: usize) -> usize {
    match item {
        Item::Entry(text) => wrapped(text, width.saturating_sub(2).max(1)).len() + 1,
        Item::Text(lines) => lines.len(),
        Item::Error(text) | Item::Note(text) => wrapped(text, width.max(1)).len(),
        Item::Table(table) => table.frame_lines() + table.rows().min(INLINE) + usize::from(table.rows() > INLINE) + 1,
    }
}

/// The lines `from` up to `to` of `item`.
fn render(item: &Item, from: usize, to: usize, width: usize) -> Vec<Line<'static>> {
    let dim = Style::default().fg(Color::DarkGray);
    let lines: Vec<Line<'static>> = match item {
        Item::Entry(text) => {
            let shaded = Style::default().bg(ENTRY);
            let mut lines = vec![Line::raw("")];
            for (place, line) in wrapped(text, width.saturating_sub(2).max(1)).into_iter().enumerate() {
                let prompt = if place == 0 { "› " } else { "  " };
                let padding = " ".repeat(width.saturating_sub(2 + line.width()));
                lines.push(Line::from(vec![
                    Span::styled(prompt, shaded.fg(Color::Cyan)),
                    Span::styled(line, shaded),
                    Span::styled(padding, shaded),
                ]));
            }
            lines
        }
        Item::Text(lines) => {
            return lines[from..to.min(lines.len())]
                .iter()
                .map(|line| Line::raw(line.clone()))
                .collect()
        }
        Item::Error(text) => wrapped(text, width.max(1))
            .into_iter()
            .map(|line| Line::styled(line, Style::default().fg(Color::Red)))
            .collect(),
        Item::Note(text) => wrapped(text, width.max(1))
            .into_iter()
            .map(|line| Line::styled(line, dim))
            .collect(),
        Item::Table(table) => {
            let cells = table.cells(0, INLINE);
            let mut lines = table.header(0, width);
            lines.extend(table.lines(&cells, 0, width, None));
            lines.extend(table.footer(0, width));
            if table.rows() > INLINE {
                lines.push(Line::styled(
                    format!("… {} rows in all · Ctrl-X pages them", count(table.rows())),
                    dim,
                ));
            }
            lines.push(Line::styled(
                format!(
                    "({} row{})",
                    count(table.rows()),
                    if table.rows() == 1 { "" } else { "s" }
                ),
                dim,
            ));
            lines
        }
    };
    lines.into_iter().skip(from).take(to - from).collect()
}

/// `number` with commas between thousands, e.g. `2,000,000`.
fn count(number: usize) -> String {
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

fn draw_pager(frame: &mut Frame, area: Rect, table: &Table, pager: &Pager) {
    let (row, column) = (pager.row, pager.column);
    let width = area.width as usize;
    let mut lines = table.header(column, width);
    let page = (area.height as usize).saturating_sub(1 + table.frame_lines());
    let cells = table.cells(row, page);
    lines.extend(table.lines(&cells, column, width, pager.search.as_deref()));
    lines.extend(table.footer(column, width));
    let body = Rect {
        height: area.height.saturating_sub(1),
        ..area
    };
    frame.render_widget(Paragraph::new(lines), body);
    let last = (row + page).min(table.rows());
    let status = match (&pager.typing, &pager.message) {
        (Some(typing), _) => format!(" /{typing}"),
        _ if pager.searching.is_some() => format!(
            " searching for \"{}\" · {} rows left · Esc stops",
            pager.search.as_deref().unwrap_or_default(),
            count(pager.searching.as_ref().map_or(0, |searching| searching.left))
        ),
        (None, Some(message)) => format!(" {message}"),
        (None, None) => format!(
            " rows {}–{} of {} · column {} of {} · / search · y copy rows · Y copy all · [ ] tables · q returns",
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
    if let Some(typing) = &pager.typing {
        frame.set_cursor_position((status_area.x + 2 + typing.width() as u16, status_area.y));
    }
}

/// Starts a search of `table` from row `from` for the pager's text; see
/// `App::search_step()`.
fn look(pager: &mut Pager, table: &Table, from: usize, down: bool) {
    if pager.search.is_none() {
        pager.message = Some("/ searches".to_string());
        return;
    }
    let count = table.rows();
    pager.searching = (count > 0).then(|| Searching {
        down,
        next: from % count.max(1),
        left: count,
    });
}

/// The choices of `menu`, in columns at the bottom of `area`, the one chosen marked.
fn draw_menu(frame: &mut Frame, area: Rect, menu: &Menu) {
    let widest = menu.choices.iter().map(|choice| choice.width()).max().unwrap_or(0) + 2;
    let across = ((area.width as usize).saturating_sub(2) / widest).max(1);
    let rows = menu.choices.len().div_ceil(across).min(8);
    let height = (rows as u16 + 2).min(area.height);
    let box_area = Rect {
        y: area.y + area.height - height,
        height,
        ..area
    };
    frame.render_widget(Clear, box_area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(" Tab, Shift-Tab choose · Enter takes · Esc closes ")
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    // The rows shown keep the chosen one in sight.
    let first_row = menu
        .chosen
        .map_or(0, |chosen| (chosen / across).saturating_sub(rows - 1));
    let lines: Vec<Line> = (first_row..first_row + rows)
        .map(|row| {
            let spans: Vec<Span> = (0..across)
                .filter_map(|column| {
                    let place = row * across + column;
                    let choice = menu.choices.get(place)?;
                    let text = format!("{choice:<width$}", width = widest);
                    Some(match menu.chosen == Some(place) {
                        true => Span::styled(text, Style::default().add_modifier(Modifier::REVERSED)),
                        false => Span::raw(text),
                    })
                })
                .collect();
            Line::from(spans)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_search(frame: &mut Frame, area: Rect, found: &[String], query: &str, chosen: usize) {
    let height = (found.len().min(10) as u16 + 3).min(area.height);
    let box_area = Rect {
        y: area.y + area.height - height,
        height,
        ..area
    };
    frame.render_widget(Clear, box_area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" search history: {query}▏"))
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    let chosen = chosen.min(found.len().saturating_sub(1));
    let lines: Vec<Line> = found
        .iter()
        .enumerate()
        .take(inner.height as usize)
        .map(|(place, entry)| {
            let text = entry.replace('\n', " ⏎ ");
            match place == chosen {
                true => Line::styled(format!("› {text}"), Style::default().add_modifier(Modifier::REVERSED)),
                false => Line::raw(format!("  {text}")),
            }
        })
        .rev()
        .collect();
    let padding = (inner.height as usize).saturating_sub(lines.len());
    let mut shown: Vec<Line> = vec![Line::raw(""); padding];
    shown.extend(lines);
    frame.render_widget(Paragraph::new(shown), inner);
}

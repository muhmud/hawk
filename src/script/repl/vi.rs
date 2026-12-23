//! Vi keys for the entry being typed in the full-screen REPL, on when `~/.inputrc` has
//! `set editing-mode vi` or `.vi` turns them on.
//!
//! normal     the mode in which keys are commands, e.g. `dw`. Esc goes to it.
//! insert     the mode in which keys are typed in, as without vi keys. `i`, `a`, `o`
//!            and the like go to it, and an entry starts in it.
//! motion     a key that moves the cursor, e.g. `w`, which an operator also takes as
//!            the text it works on, e.g. `dw`
//! operator   `d`, `c` or `y`, waiting for a motion, or doubled for whole lines (`dd`)
//! object     what `i` or `a` after an operator takes, e.g. `ciw` a word, `di"` the
//!            inside of a string, `da(` a bracketed group with its brackets
//! count      digits before a command, which repeat it, e.g. `3dw` or `d3w`
//! offset     a place in the entry's text in characters, where a line break is one
//!
//! NOTE: the entry is worked on as one run of characters, so motions such as `w` cross
//! lines as in vim. The screen keeps `Input` as rows; `Input::offset()` and
//! `Input::set_at()` convert.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::input::Input;

/// What the screen does after a key in normal mode.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Done,
    /// Run the entry, as Enter does.
    Submit,
    /// Go to the entry before in the history, as `k` does on the first line.
    Older,
    Newer,
    /// The key is not a vi command, e.g. Ctrl-C; the screen handles it.
    Pass,
}

/// How an operator takes the text between the cursor and where a motion goes.
#[derive(Clone, Copy, PartialEq)]
enum Reach {
    /// Up to the place, not with it, e.g. `w`.
    Before,
    /// Up to the place and with it, e.g. `e`.
    With,
    /// The whole lines from the cursor's to the place's, e.g. `j`.
    Lines,
}

#[derive(Default)]
pub struct Vi {
    pub on: bool,
    pub normal: bool,
    count: usize,
    operator: Option<(char, usize)>,
    /// A key that waits for a character: `f`, `F`, `t`, `T`, `r`, `g`, or `i` or `a`
    /// for an object after an operator.
    waiting: Option<char>,
    /// The text `y`, `d` and `c` last took, and whether it is whole lines.
    register: (String, bool),
    /// Whether `y`, `d`, `c` and `p` share the system clipboard; see `clipboard`.
    system: bool,
    last_find: Option<(char, char)>,
    undo: Vec<(String, usize)>,
    redo: Vec<(String, usize)>,
}

/// The most changes `u` undoes.
const UNDO: usize = 200;

/// The entry as characters, and the cursor.
struct Text {
    chars: Vec<char>,
    at: usize,
}

/// A kind of character, for moving by words: a word is a run of one kind.
fn kind(letter: char, big: bool) -> u8 {
    match letter {
        letter if letter.is_whitespace() => 0,
        _ if big => 1,
        letter if letter.is_alphanumeric() || letter == '_' => 1,
        _ => 2,
    }
}

impl Text {
    fn of(input: &Input) -> Text {
        Text {
            chars: input.text().chars().collect(),
            at: input.offset(),
        }
    }

    fn string(&self, from: usize, to: usize) -> String {
        self.chars[from..to].iter().collect()
    }

    fn line_start(&self, at: usize) -> usize {
        self.chars[..at]
            .iter()
            .rposition(|letter| *letter == '\n')
            .map_or(0, |place| place + 1)
    }

    /// The place of the line break that ends the line `at` is in, or the end.
    fn line_end(&self, at: usize) -> usize {
        self.chars[at..]
            .iter()
            .position(|letter| *letter == '\n')
            .map_or(self.chars.len(), |place| at + place)
    }

    fn first_letter(&self, at: usize) -> usize {
        let (start, end) = (self.line_start(at), self.line_end(at));
        (start..end)
            .find(|place| !self.chars[*place].is_whitespace())
            .unwrap_or(start)
    }

    /// Where the cursor stands in normal mode: on a character of its line, not after
    /// the last one, unless the line is empty.
    fn settle(&mut self) {
        self.at = self.at.min(self.chars.len());
        if self.at > self.line_start(self.at) && self.at == self.line_end(self.at) {
            self.at -= 1;
        }
    }

    /// The place `count` lines down, or up when `count` is negative, in the same column
    /// as far as that line reaches; `None` past the first or last line.
    fn line_moved(&self, count: isize) -> Option<usize> {
        let column = self.at - self.line_start(self.at);
        let mut start = self.line_start(self.at);
        for _ in 0..count.unsigned_abs() {
            start = match count > 0 {
                true => {
                    let end = self.line_end(start);
                    if end == self.chars.len() {
                        return None;
                    }
                    end + 1
                }
                false if start == 0 => return None,
                false => self.line_start(start - 1),
            };
        }
        Some((start + column).min(self.line_end(start)))
    }

    fn word_forward(&self, mut at: usize, big: bool) -> usize {
        let len = self.chars.len();
        if at < len {
            let first = kind(self.chars[at], big);
            while at < len && first != 0 && kind(self.chars[at], big) == first {
                at += 1;
            }
            while at < len && kind(self.chars[at], big) == 0 {
                at += 1;
            }
        }
        at
    }

    fn word_end(&self, mut at: usize, big: bool) -> usize {
        let len = self.chars.len();
        if at + 1 >= len {
            return at;
        }
        at += 1;
        while at < len && kind(self.chars[at], big) == 0 {
            at += 1;
        }
        let this = kind(self.chars[at.min(len - 1)], big);
        while at + 1 < len && kind(self.chars[at + 1], big) == this {
            at += 1;
        }
        at.min(len - 1)
    }

    fn word_back(&self, mut at: usize, big: bool) -> usize {
        while at > 0 && kind(self.chars[at - 1], big) == 0 {
            at -= 1;
        }
        if at > 0 {
            let this = kind(self.chars[at - 1], big);
            while at > 0 && kind(self.chars[at - 1], big) == this {
                at -= 1;
            }
        }
        at
    }

    /// The text the object `letter` takes around the cursor, from and to, with what
    /// surrounds it if `around`; see `object` above.
    fn object(&self, letter: char, around: bool) -> Option<(usize, usize)> {
        let len = self.chars.len();
        match letter {
            'w' | 'W' => {
                let big = letter == 'W';
                let at = self.at.min(len.checked_sub(1)?);
                let this = kind(self.chars[at], big);
                let mut from = at;
                while from > 0 && kind(self.chars[from - 1], big) == this && self.chars[from - 1] != '\n' {
                    from -= 1;
                }
                let mut to = at + 1;
                while to < len && kind(self.chars[to], big) == this && self.chars[to] != '\n' {
                    to += 1;
                }
                if around {
                    let before = to;
                    while to < len && self.chars[to] == ' ' {
                        to += 1;
                    }
                    if to == before {
                        while from > 0 && self.chars[from - 1] == ' ' {
                            from -= 1;
                        }
                    }
                }
                Some((from, to))
            }
            '"' | '\'' | '`' => {
                let (start, end) = (self.line_start(self.at), self.line_end(self.at));
                let quotes: Vec<usize> = (start..end).filter(|place| self.chars[*place] == letter).collect();
                // The pair the cursor is in or on, or the first after it.
                let pair = quotes.chunks(2).find(|pair| pair.len() == 2 && pair[1] >= self.at)?;
                Some(match around {
                    true => (pair[0], pair[1] + 1),
                    false => (pair[0] + 1, pair[1]),
                })
            }
            '(' | ')' | 'b' | '{' | '}' | 'B' | '[' | ']' | '<' | '>' => {
                let (open, close) = match letter {
                    '(' | ')' | 'b' => ('(', ')'),
                    '{' | '}' | 'B' => ('{', '}'),
                    '[' | ']' => ('[', ']'),
                    _ => ('<', '>'),
                };
                let mut depth = 0;
                let mut from = None;
                for place in (0..=self.at.min(len.checked_sub(1)?)).rev() {
                    let letter = self.chars[place];
                    if letter == close && place != self.at {
                        depth += 1;
                    } else if letter == open {
                        if depth == 0 {
                            from = Some(place);
                            break;
                        }
                        depth -= 1;
                    }
                }
                let from = from?;
                let mut depth = 0;
                let to = (from + 1..len).find(|place| {
                    let letter = self.chars[*place];
                    if letter == open {
                        depth += 1;
                    } else if letter == close {
                        if depth == 0 {
                            return true;
                        }
                        depth -= 1;
                    }
                    false
                })?;
                Some(match around {
                    true => (from, to + 1),
                    false => (from + 1, to),
                })
            }
            _ => None,
        }
    }

    /// The place of `letter` found by `f`, `F`, `t` or `T` on the cursor's line.
    fn find(&self, how: char, letter: char, from: usize) -> Option<usize> {
        let (start, end) = (self.line_start(from), self.line_end(from));
        match how {
            'f' | 't' => {
                let skip = if how == 't' { 2 } else { 1 };
                let found = (from + skip..end).find(|place| self.chars[*place] == letter)?;
                Some(if how == 't' { found - 1 } else { found })
            }
            _ => {
                let skip = if how == 'T' { 1 } else { 0 };
                let found = (start..from.saturating_sub(skip))
                    .rev()
                    .find(|place| self.chars[*place] == letter)?;
                Some(if how == 'T' { found + 1 } else { found })
            }
        }
    }
}

impl Vi {
    /// Turns on `system`.
    pub fn sharing(self) -> Vi {
        Vi { system: true, ..self }
    }

    /// Whether vi keys are wanted: as `repl.vi` in the settings says, or else whether
    /// `~/.inputrc` asks for them.
    pub fn wanted() -> bool {
        if let Some(on) = crate::config::load().0.vi {
            return on;
        }
        let Some(home) = std::env::var_os("HOME") else {
            return false;
        };
        std::fs::read_to_string(std::path::Path::new(&home).join(".inputrc")).is_ok_and(|text| {
            text.lines().any(|line| {
                let words: Vec<&str> = line.split_whitespace().collect();
                words == ["set", "editing-mode", "vi"]
            })
        })
    }

    pub fn new(on: bool) -> Vi {
        Vi { on, ..Vi::default() }
    }

    /// Keeps the entry as it is, for `u` to go back to, before a change.
    pub fn remember(&mut self, input: &Input) {
        self.undo.push((input.text(), input.offset()));
        if self.undo.len() > UNDO {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// Goes to normal mode, the cursor stepping back onto the character it was after.
    pub fn escape(&mut self, input: &mut Input) {
        self.normal = true;
        self.reset();
        let mut text = Text::of(input);
        if text.at > text.line_start(text.at) {
            text.at -= 1;
        }
        text.settle();
        input.set_at(&text.string(0, text.chars.len()), text.at);
    }

    /// Goes to insert mode, for a new entry.
    pub fn start(&mut self) {
        self.normal = false;
        self.reset();
        self.undo.clear();
        self.redo.clear();
    }

    fn reset(&mut self) {
        self.count = 0;
        self.operator = None;
        self.waiting = None;
    }

    /// What is pending, for the status line, e.g. `2d`.
    pub fn pending(&self) -> String {
        let mut shown = String::new();
        if let Some((operator, count)) = self.operator {
            if count > 0 {
                shown.push_str(&count.to_string());
            }
            shown.push(operator);
        }
        if self.count > 0 {
            shown.push_str(&self.count.to_string());
        }
        shown.extend(self.waiting);
        shown
    }

    /// Acts on `key` in normal mode.
    pub fn key(&mut self, key: KeyEvent, input: &mut Input) -> Outcome {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let letter = match key.code {
            KeyCode::Char('r') if control => {
                self.reset();
                if let Some((text, at)) = self.redo.pop() {
                    self.undo.push((input.text(), input.offset()));
                    input.set_at(&text, at);
                }
                return Outcome::Done;
            }
            _ if control => return Outcome::Pass,
            KeyCode::Char(letter) => letter,
            KeyCode::Enter => {
                self.reset();
                return Outcome::Submit;
            }
            KeyCode::Esc => {
                self.reset();
                return Outcome::Done;
            }
            KeyCode::Left | KeyCode::Backspace => 'h',
            KeyCode::Right => 'l',
            KeyCode::Up => 'k',
            KeyCode::Down => 'j',
            KeyCode::Home => '0',
            KeyCode::End => '$',
            KeyCode::Delete => 'x',
            _ => return Outcome::Pass,
        };
        let mut text = Text::of(input);
        let outcome = self.act(letter, &mut text, input);
        if self.normal {
            text.settle();
        }
        input.set_at(&text.string(0, text.chars.len()), text.at);
        outcome
    }

    fn act(&mut self, letter: char, text: &mut Text, input: &Input) -> Outcome {
        if let Some(waiting) = self.waiting.take() {
            return match waiting {
                'r' => {
                    let count = self.count.max(1);
                    self.reset();
                    let end = text.line_end(text.at);
                    if text.at + count <= end {
                        self.remember(input);
                        for place in text.at..text.at + count {
                            text.chars[place] = letter;
                        }
                        text.at += count - 1;
                    }
                    Outcome::Done
                }
                'g' if letter == 'g' => self.motion_key('g', None, text, input),
                'g' => {
                    self.reset();
                    Outcome::Done
                }
                'i' | 'a' => {
                    let operator = self.operator.map(|(operator, _)| operator);
                    self.reset();
                    if let (Some(operator), Some((from, to))) = (operator, text.object(letter, waiting == 'a')) {
                        self.operate(operator, text, from, to, Reach::Before, input);
                    }
                    Outcome::Done
                }
                how => {
                    self.last_find = Some((how, letter));
                    self.motion_key(how, Some(letter), text, input)
                }
            };
        }
        if letter.is_ascii_digit() && (letter != '0' || self.count > 0) {
            self.count = self.count * 10 + letter.to_digit(10).unwrap_or(0) as usize;
            return Outcome::Done;
        }
        if matches!(letter, 'f' | 'F' | 't' | 'T' | 'r' | 'g') {
            self.waiting = Some(letter);
            return Outcome::Done;
        }
        if let Some((operator, _)) = self.operator {
            if matches!(letter, 'i' | 'a') {
                self.waiting = Some(letter);
                return Outcome::Done;
            }
            if letter == operator {
                let count = self.total();
                self.reset();
                let start = text.line_start(text.at);
                let mut end = text.line_end(text.at);
                for _ in 1..count {
                    if end < text.chars.len() {
                        end = text.line_end(end + 1);
                    }
                }
                self.operate(operator, text, start, end, Reach::Lines, input);
                return Outcome::Done;
            }
            return self.motion_key(letter, None, text, input);
        }
        let count = self.count.max(1);
        match letter {
            'd' | 'c' | 'y' => {
                self.operator = Some((letter, self.count));
                self.count = 0;
                return Outcome::Done;
            }
            'j' | 'k' => {
                self.reset();
                let step = if letter == 'j' {
                    count as isize
                } else {
                    -(count as isize)
                };
                return match text.line_moved(step) {
                    Some(at) => {
                        text.at = at;
                        Outcome::Done
                    }
                    None if letter == 'k' => Outcome::Older,
                    None => Outcome::Newer,
                };
            }
            _ => {}
        }
        self.reset();
        let at = text.at;
        let (start, end) = (text.line_start(at), text.line_end(at));
        match letter {
            'i' => self.insert(input),
            'a' => {
                text.at = (at + 1).min(end);
                self.insert(input);
            }
            'I' => {
                text.at = text.first_letter(at);
                self.insert(input);
            }
            'A' => {
                text.at = end;
                self.insert(input);
            }
            'o' => {
                self.insert(input);
                text.chars.insert(end, '\n');
                text.at = end + 1;
            }
            'O' => {
                self.insert(input);
                text.chars.insert(start, '\n');
                text.at = start;
            }
            'x' | 's' if at < end => {
                let to = (at + count).min(end);
                self.operate(
                    if letter == 'x' { 'd' } else { 'c' },
                    text,
                    at,
                    to,
                    Reach::Before,
                    input,
                );
            }
            's' => self.insert(input),
            'X' if at > start => {
                let from = at.saturating_sub(count).max(start);
                self.operate('d', text, from, at, Reach::Before, input);
            }
            'D' | 'C' => {
                let operator = if letter == 'D' { 'd' } else { 'c' };
                self.operate(operator, text, at, end, Reach::Before, input);
            }
            'S' => self.operate('c', text, start, end, Reach::Lines, input),
            'Y' => self.operate('y', text, start, end, Reach::Lines, input),
            'p' | 'P' => self.put(letter == 'p', count, text, input),
            'J' if end < text.chars.len() => {
                self.remember(input);
                let mut after = end + 1;
                while after < text.chars.len() && text.chars[after] == ' ' {
                    after += 1;
                }
                text.chars.splice(end..after, [' ']);
                text.at = end;
            }
            '~' if at < end => {
                self.remember(input);
                let to = (at + count).min(end);
                for place in at..to {
                    let letter = text.chars[place];
                    text.chars[place] = match letter.is_uppercase() {
                        true => letter.to_lowercase().next().unwrap_or(letter),
                        false => letter.to_uppercase().next().unwrap_or(letter),
                    };
                }
                text.at = to;
            }
            'u' => {
                if let Some((undone, at)) = self.undo.pop() {
                    self.redo.push((input.text(), input.offset()));
                    text.chars = undone.chars().collect();
                    text.at = at;
                }
            }
            ';' | ',' => {
                if let Some((how, found)) = self.last_find {
                    let how = match letter {
                        ',' => match how {
                            'f' => 'F',
                            'F' => 'f',
                            't' => 'T',
                            _ => 't',
                        },
                        _ => how,
                    };
                    return self.motion_key(how, Some(found), text, input);
                }
            }
            motion => {
                self.count = count;
                return self.motion_key(motion, None, text, input);
            }
        }
        Outcome::Done
    }

    /// The count of a command and of the operator before it, multiplied, e.g. 6 for
    /// `2d3w`.
    fn total(&self) -> usize {
        self.count.max(1) * self.operator.map_or(1, |(_, count)| count.max(1))
    }

    fn insert(&mut self, input: &Input) {
        self.remember(input);
        self.normal = false;
    }

    /// Moves by the motion `letter`, or applies the operator waiting to the text it
    /// goes over.
    fn motion_key(&mut self, letter: char, found: Option<char>, text: &mut Text, input: &Input) -> Outcome {
        let count = self.total();
        let operator = self.operator.map(|(operator, _)| operator);
        self.reset();
        let at = text.at;
        let mut target = at;
        let mut reach = Reach::Before;
        for _ in 0..count {
            let (next, how) = match letter {
                'h' => (target.saturating_sub(1).max(text.line_start(at)), Reach::Before),
                'l' => {
                    let end = text.line_end(at);
                    let limit = if operator.is_some() {
                        end
                    } else {
                        end.saturating_sub(1).max(text.line_start(at))
                    };
                    ((target + 1).min(limit), Reach::Before)
                }
                'j' | 'k' => {
                    let moved = Text {
                        chars: text.chars.clone(),
                        at: target,
                    };
                    match moved.line_moved(if letter == 'j' { 1 } else { -1 }) {
                        Some(next) => (next, Reach::Lines),
                        None => return Outcome::Done,
                    }
                }
                'w' | 'W' if operator == Some('c') && !text.chars.get(target).is_some_and(|l| l.is_whitespace()) => {
                    (text.word_end(target, letter == 'W'), Reach::With)
                }
                'w' | 'W' => (text.word_forward(target, letter == 'W'), Reach::Before),
                'e' | 'E' => (text.word_end(target, letter == 'E'), Reach::With),
                'b' | 'B' => (text.word_back(target, letter == 'B'), Reach::Before),
                '0' => (text.line_start(at), Reach::Before),
                '^' => (text.first_letter(at), Reach::Before),
                '$' => (
                    text.line_end(at)
                        .saturating_sub(usize::from(operator.is_none()))
                        .max(text.line_start(at)),
                    Reach::With,
                ),
                'g' => (0, Reach::Lines),
                'G' => (text.line_start(text.chars.len()), Reach::Lines),
                'f' | 'F' | 't' | 'T' => match text.find(letter, found.unwrap_or(' '), target) {
                    Some(next) => (
                        next,
                        if matches!(letter, 'f' | 't') {
                            Reach::With
                        } else {
                            Reach::Before
                        },
                    ),
                    None => return Outcome::Done,
                },
                _ => return Outcome::Done,
            };
            target = next;
            reach = how;
        }
        match operator {
            None => text.at = target,
            Some(operator) => {
                // `dw` on a line's last word stops at its end.
                if matches!(letter, 'w' | 'W') && text.line_end(at) < target {
                    target = text.line_end(at).max(at);
                }
                if letter == '$' && operator != 'y' {
                    reach = Reach::Before;
                }
                let (from, to) = (at.min(target), at.max(target));
                self.operate(operator, text, from, to, reach, input);
            }
        }
        Outcome::Done
    }

    /// Applies `operator` to the text from `from` to `to` taken as `reach` says.
    fn operate(&mut self, operator: char, text: &mut Text, from: usize, to: usize, reach: Reach, input: &Input) {
        let (mut from, mut to) = match reach {
            Reach::Before => (from, to),
            Reach::With => (from, (to + 1).min(text.chars.len())),
            Reach::Lines => (text.line_start(from), text.line_end(to)),
        };
        let lines = reach == Reach::Lines;
        self.register = (text.string(from, to), lines);
        if self.system {
            let (taken, lines) = &self.register;
            super::clipboard::copy(&match lines {
                true => format!("{taken}\n"),
                false => taken.clone(),
            });
        }
        match operator {
            'y' => text.at = from,
            'd' => {
                self.remember(input);
                if lines {
                    // A line goes with the line break after it, or before it if last.
                    if to < text.chars.len() {
                        to += 1;
                    } else {
                        from = from.saturating_sub(1);
                    }
                }
                text.chars.drain(from..to);
                let place = from.min(text.chars.len());
                text.at = match lines {
                    true => text.first_letter(text.line_start(place)),
                    false => place,
                };
            }
            _ => {
                self.remember(input);
                text.chars.drain(from..to);
                text.at = from;
                self.normal = false;
            }
        }
    }

    /// Puts the register after the cursor, or before it, `count` times.
    fn put(&mut self, after: bool, count: usize, text: &mut Text, input: &Input) {
        let pasted = self
            .system
            .then(super::clipboard::paste)
            .flatten()
            .map(|text| match text.strip_suffix('\n') {
                Some(lines) => (lines.to_string(), true),
                None => (text, false),
            });
        let (put, lines) = pasted.unwrap_or_else(|| self.register.clone());
        if put.is_empty() && !lines {
            return;
        }
        self.remember(input);
        let repeated: Vec<char> = match lines {
            true => vec![put.as_str(); count].join("\n").chars().collect(),
            false => put.repeat(count).chars().collect(),
        };
        match (lines, after) {
            (true, true) => {
                let end = text.line_end(text.at);
                let mut added = vec!['\n'];
                added.extend(&repeated);
                text.chars.splice(end..end, added);
                text.at = end + 1;
            }
            (true, false) => {
                let start = text.line_start(text.at);
                let mut added = repeated.clone();
                added.push('\n');
                text.chars.splice(start..start, added);
                text.at = start;
            }
            (false, _) => {
                let at = match after && text.at < text.line_end(text.at) {
                    true => text.at + 1,
                    false => text.at,
                };
                let length = repeated.len();
                text.chars.splice(at..at, repeated);
                text.at = at + length - 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The entry and cursor after `keys` in normal mode, from `text` with the cursor at
    /// `at`, with `|` marking the cursor.
    fn after(text: &str, at: usize, keys: &str) -> String {
        let mut input = Input::new();
        input.set_at(text, at);
        let mut vi = Vi::new(true);
        vi.normal = true;
        for letter in keys.chars() {
            let code = match letter {
                '⎋' => {
                    vi.escape(&mut input);
                    continue;
                }
                letter if !vi.normal => {
                    input.insert(letter);
                    continue;
                }
                letter => KeyCode::Char(letter),
            };
            vi.key(KeyEvent::new(code, KeyModifiers::NONE), &mut input);
        }
        let mut shown = input.text();
        let place = shown
            .char_indices()
            .nth(input.offset())
            .map_or(shown.len(), |(at, _)| at);
        shown.insert(place, '|');
        shown
    }

    #[test]
    fn motions_move_by_words_and_lines() {
        assert_eq!(after("orders:head(3)", 0, "w"), "orders|:head(3)");
        assert_eq!(after("orders:head(3)", 0, "ww"), "orders:|head(3)");
        assert_eq!(after("orders:head(3)", 0, "W"), "orders:head(3|)");
        assert_eq!(after("orders:head(3)", 0, "e"), "order|s:head(3)");
        assert_eq!(after("orders:head(3)", 13, "b"), "orders:head(|3)");
        assert_eq!(after("ab cd", 0, "$"), "ab c|d");
        assert_eq!(after("ab cd", 4, "0"), "|ab cd");
        assert_eq!(after("ab cd", 0, "fd"), "ab c|d");
        assert_eq!(after("ab cd", 0, "tc"), "ab| cd");
        assert_eq!(after("abc\nde", 2, "j"), "abc\nd|e");
        assert_eq!(after("abc\nde\nfg", 0, "G"), "abc\nde\n|fg");
    }

    #[test]
    fn operators_change_what_motions_cover() {
        assert_eq!(after("one two three", 0, "dw"), "|two three");
        assert_eq!(after("one two three", 0, "d2w"), "|three");
        assert_eq!(after("one two three", 0, "2dw"), "|three");
        assert_eq!(after("one two", 4, "dw"), "one| ");
        assert_eq!(after("one two three", 0, "cwfour⎋"), "fou|r two three");
        assert_eq!(after("one two", 0, "de"), "| two");
        assert_eq!(after("one two", 2, "d$"), "o|n");
        assert_eq!(after("one two", 4, "D"), "one| ");
        assert_eq!(after("a\nb\nc", 2, "dd"), "a\n|c");
        assert_eq!(after("a\nb\nc", 4, "dd"), "a\n|b");
        assert_eq!(after("a\nb\nc", 0, "2dd"), "|c");
        assert_eq!(after("a\nb", 0, "ddp"), "b\n|a");
        assert_eq!(after("ab", 0, "xp"), "b|a");
        assert_eq!(after("abc", 0, "yyP"), "|abc\nabc");
        assert_eq!(after("abc", 1, "r-"), "a|-c");
        assert_eq!(after("ab\n  cd", 0, "J"), "ab| cd");
        assert_eq!(after("one two three", 5, "ciwX⎋"), "one |X three");
        assert_eq!(after("one two three", 5, "daw"), "one |three");
        assert_eq!(after("where 'qty > 5'", 9, "ci'x⎋"), "where '|x'");
        assert_eq!(after("where 'qty > 5'", 0, "da'"), "where| ");
        assert_eq!(after("f(a, g(b), c)", 3, "di("), "f(|)");
        assert_eq!(after("f(a, g(b), c)", 7, "da("), "f(a, g|, c)");
        assert_eq!(after("x { 'a', 'b' }", 5, "ci{ 'c' ⎋"), "x { 'c'| }");
    }

    #[test]
    fn insert_commands_and_undo() {
        assert_eq!(after("ab", 0, "ix⎋"), "|xab");
        assert_eq!(after("ab", 0, "ax⎋"), "a|xb");
        assert_eq!(after("ab", 0, "Ax⎋"), "ab|x");
        assert_eq!(after("  ab", 3, "Ix⎋"), "  |xab");
        assert_eq!(after("ab", 0, "ox⎋"), "ab\n|x");
        assert_eq!(after("ab", 0, "Ox⎋"), "|x\nab");
        assert_eq!(after("one two", 0, "dwu"), "|one two");
        assert_eq!(after("ab", 0, "ixy⎋u"), "|ab");
    }
}

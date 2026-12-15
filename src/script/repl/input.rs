//! The text of an entry being typed, over several lines, and where the cursor is in it.
//!
//! row      a line of the entry, from 0
//! column   a place between characters of a row, from 0, counted in characters

#[derive(Default)]
pub struct Input {
    lines: Vec<String>,
    row: usize,
    column: usize,
}

/// Whether `letter` is part of a word, for moving and deleting by words.
fn wordy(letter: char) -> bool {
    letter.is_alphanumeric() || letter == '_'
}

impl Input {
    pub fn new() -> Input {
        Input {
            lines: vec![String::new()],
            row: 0,
            column: 0,
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// The row and column of the cursor.
    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.column)
    }

    /// The text before the cursor.
    pub fn before(&self) -> String {
        let mut text = self.lines[..self.row].join("\n");
        if self.row > 0 {
            text.push('\n');
        }
        text.push_str(&self.lines[self.row][..self.byte(self.row, self.column)]);
        text
    }

    /// The place of the cursor in `text()`, in characters.
    pub fn offset(&self) -> usize {
        self.lines[..self.row]
            .iter()
            .map(|line| line.chars().count() + 1)
            .sum::<usize>()
            + self.column
    }

    /// Puts `text` in place of the entry, with the cursor at `offset` characters into it.
    pub fn set_at(&mut self, text: &str, offset: usize) {
        self.lines = text.split('\n').map(str::to_string).collect();
        let mut left = offset;
        self.row = 0;
        while self.row + 1 < self.lines.len() && left > self.length(self.row) {
            left -= self.length(self.row) + 1;
            self.row += 1;
        }
        self.column = left.min(self.length(self.row));
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    /// Whether the cursor is after the last character.
    pub fn at_end(&self) -> bool {
        self.row + 1 == self.lines.len() && self.column == self.length(self.row)
    }

    /// Puts `text` in place of the entry, with the cursor at its end.
    pub fn set(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
        self.row = self.lines.len() - 1;
        self.column = self.length(self.row);
    }

    pub fn clear(&mut self) {
        *self = Input::new();
    }

    fn length(&self, row: usize) -> usize {
        self.lines[row].chars().count()
    }

    /// The place in bytes of `column` in `row`.
    fn byte(&self, row: usize, column: usize) -> usize {
        self.lines[row]
            .char_indices()
            .nth(column)
            .map_or(self.lines[row].len(), |(at, _)| at)
    }

    pub fn insert(&mut self, letter: char) {
        match letter {
            '\n' => self.newline(),
            '\r' => {}
            '\t' => self.insert_str("  "),
            letter => {
                let at = self.byte(self.row, self.column);
                self.lines[self.row].insert(at, letter);
                self.column += 1;
            }
        }
    }

    pub fn insert_str(&mut self, text: &str) {
        for letter in text.chars() {
            self.insert(letter);
        }
    }

    pub fn newline(&mut self) {
        let at = self.byte(self.row, self.column);
        let rest = self.lines[self.row].split_off(at);
        self.lines.insert(self.row + 1, rest);
        self.row += 1;
        self.column = 0;
    }

    pub fn backspace(&mut self) {
        if self.column > 0 {
            self.column -= 1;
            let at = self.byte(self.row, self.column);
            self.lines[self.row].remove(at);
        } else if self.row > 0 {
            let line = self.lines.remove(self.row);
            self.row -= 1;
            self.column = self.length(self.row);
            self.lines[self.row].push_str(&line);
        }
    }

    pub fn delete(&mut self) {
        if self.column < self.length(self.row) {
            let at = self.byte(self.row, self.column);
            self.lines[self.row].remove(at);
        } else if self.row + 1 < self.lines.len() {
            let line = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&line);
        }
    }

    pub fn left(&mut self) {
        if self.column > 0 {
            self.column -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.column = self.length(self.row);
        }
    }

    pub fn right(&mut self) {
        if self.column < self.length(self.row) {
            self.column += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.column = 0;
        }
    }

    pub fn home(&mut self) {
        self.column = 0;
    }

    pub fn end(&mut self) {
        self.column = self.length(self.row);
    }

    /// Moves up a row, and gives whether there was one.
    pub fn up(&mut self) -> bool {
        if self.row == 0 {
            return false;
        }
        self.row -= 1;
        self.column = self.column.min(self.length(self.row));
        true
    }

    /// Moves down a row, and gives whether there was one.
    pub fn down(&mut self) -> bool {
        if self.row + 1 == self.lines.len() {
            return false;
        }
        self.row += 1;
        self.column = self.column.min(self.length(self.row));
        true
    }

    /// The column of the start of the word before the cursor, in its row.
    fn word_start(&self) -> usize {
        let letters: Vec<char> = self.lines[self.row].chars().collect();
        let mut column = self.column;
        while column > 0 && !wordy(letters[column - 1]) {
            column -= 1;
        }
        while column > 0 && wordy(letters[column - 1]) {
            column -= 1;
        }
        column
    }

    pub fn word_left(&mut self) {
        match self.column {
            0 => self.left(),
            _ => self.column = self.word_start(),
        }
    }

    pub fn word_right(&mut self) {
        let letters: Vec<char> = self.lines[self.row].chars().collect();
        if self.column == letters.len() {
            self.right();
            return;
        }
        let mut column = self.column;
        while column < letters.len() && !wordy(letters[column]) {
            column += 1;
        }
        while column < letters.len() && wordy(letters[column]) {
            column += 1;
        }
        self.column = column;
    }

    pub fn delete_word(&mut self) {
        if self.column == 0 {
            self.backspace();
            return;
        }
        let start = self.word_start();
        let (from, to) = (self.byte(self.row, start), self.byte(self.row, self.column));
        self.lines[self.row].replace_range(from..to, "");
        self.column = start;
    }

    /// Deletes from the start of the row to the cursor.
    pub fn kill_start(&mut self) {
        let to = self.byte(self.row, self.column);
        self.lines[self.row].replace_range(..to, "");
        self.column = 0;
    }

    /// Deletes from the cursor to the end of the row.
    pub fn kill_end(&mut self) {
        let from = self.byte(self.row, self.column);
        self.lines[self.row].truncate(from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_and_join_where_the_cursor_is() {
        let mut input = Input::new();
        input.insert_str("ab");
        input.left();
        input.newline();
        assert_eq!(input.text(), "a\nb");
        assert_eq!(input.cursor(), (1, 0));
        input.backspace();
        assert_eq!(input.text(), "ab");
        assert_eq!(input.cursor(), (0, 1));
    }

    #[test]
    fn words_are_moved_over_and_deleted() {
        let mut input = Input::new();
        input.insert_str("orders:head(3)");
        input.delete_word();
        assert_eq!(input.text(), "orders:head(");
        input.word_left();
        assert_eq!(input.cursor(), (0, 7));
        input.word_left();
        assert_eq!(input.cursor(), (0, 0));
        input.word_right();
        assert_eq!(input.cursor(), (0, 6));
    }

    #[test]
    fn wide_characters_are_one_column() {
        let mut input = Input::new();
        input.insert_str("字x");
        input.left();
        input.backspace();
        assert_eq!(input.text(), "x");
    }
}

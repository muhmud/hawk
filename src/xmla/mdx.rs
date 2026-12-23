//! A parser of the MDX that pivot tables send: `SELECT` with axes, `NON EMPTY` and
//! `DIMENSION PROPERTIES`, a cube or a subselect after `FROM`, `WHERE`, and `CELL
//! PROPERTIES`. Expressions are names, sets, tuples, calls, `.Method`s and `*`. What
//! the expressions mean is `eval`'s.
//!
//! Glossary:
//!   segment  a part of a name: `[customer]`, a key such as `&[leeds]`, or a bare word

use anyhow::{anyhow, bail, Result};

#[derive(Clone, Debug, PartialEq)]
pub enum Segment {
    Name(String),
    Key(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Name(Vec<Segment>),
    Set(Vec<Expr>),
    Tuple(Vec<Expr>),
    /// A function by its name in upper case, and its arguments.
    Call(String, Vec<Expr>),
    /// `expr.Name` or `expr.Name(arguments)`, with the name in upper case.
    Method(Box<Expr>, String, Vec<Expr>),
    Number(f64),
    Text(String),
    /// A flag such as `INCLUDE_CALC_MEMBERS` or `RECURSIVE`, in upper case.
    Word(String),
    /// An argument left out, as in `DrilldownLevel(set,,,INCLUDE_CALC_MEMBERS)`.
    Empty,
}

#[derive(Debug)]
pub struct Axis {
    /// 0 for `COLUMNS`, 1 for `ROWS`, and so on.
    pub number: usize,
    pub non_empty: bool,
    pub set: Expr,
    /// The member properties asked for, in upper case, e.g. `PARENT_UNIQUE_NAME`.
    pub properties: Vec<String>,
}

#[derive(Debug)]
pub enum From {
    Cube(String),
    Select(Box<Select>),
}

#[derive(Debug)]
pub struct Select {
    pub axes: Vec<Axis>,
    pub from: From,
    pub slicer: Option<Expr>,
    /// The cell properties asked for, in upper case, or none for the default ones.
    pub cell_properties: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word(String),
    Bracketed(String),
    Key(String),
    Number(f64),
    Text(String),
    Symbol(char),
}

fn tokens(text: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    let mut tokens = Vec::new();
    let bracketed = |at: &mut usize| -> Result<String> {
        let mut name = String::new();
        *at += 1;
        loop {
            match chars.get(*at) {
                None => bail!("a name in brackets has no ]"),
                Some(']') if chars.get(*at + 1) == Some(&']') => {
                    name.push(']');
                    *at += 2;
                }
                Some(']') => {
                    *at += 1;
                    return Ok(name);
                }
                Some(c) => {
                    name.push(*c);
                    *at += 1;
                }
            }
        }
    };
    while let Some(&c) = chars.get(at) {
        match c {
            c if c.is_whitespace() => at += 1,
            '-' if chars.get(at + 1) == Some(&'-') => {
                while chars.get(at).is_some_and(|c| *c != '\n') {
                    at += 1;
                }
            }
            '/' if chars.get(at + 1) == Some(&'*') => {
                at += 2;
                while at < chars.len() && !(chars[at] == '*' && chars.get(at + 1) == Some(&'/')) {
                    at += 1;
                }
                at += 2;
            }
            '[' => tokens.push(Token::Bracketed(bracketed(&mut at)?)),
            '&' if chars.get(at + 1) == Some(&'[') => {
                at += 1;
                tokens.push(Token::Key(bracketed(&mut at)?));
            }
            '"' | '\'' => {
                let quote = c;
                let mut text = String::new();
                at += 1;
                loop {
                    match chars.get(at) {
                        None => bail!("a string has no closing {quote}"),
                        Some(&q) if q == quote && chars.get(at + 1) == Some(&quote) => {
                            text.push(quote);
                            at += 2;
                        }
                        Some(&q) if q == quote => {
                            at += 1;
                            break;
                        }
                        Some(&c) => {
                            text.push(c);
                            at += 1;
                        }
                    }
                }
                tokens.push(Token::Text(text));
            }
            c if c.is_ascii_digit() => {
                let start = at;
                while chars.get(at).is_some_and(|c| c.is_ascii_digit() || *c == '.') {
                    at += 1;
                }
                let number: String = chars[start..at].iter().collect();
                tokens.push(Token::Number(
                    number.parse().map_err(|_| anyhow!("{number} is not a number"))?,
                ));
            }
            c if c.is_alphabetic() || c == '_' || c == '$' => {
                let start = at;
                while chars
                    .get(at)
                    .is_some_and(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                {
                    at += 1;
                }
                tokens.push(Token::Word(chars[start..at].iter().collect()));
            }
            '{' | '}' | '(' | ')' | ',' | '.' | '*' | ':' | ';' | '-' | '+' => {
                tokens.push(Token::Symbol(c));
                at += 1;
            }
            c => bail!("MDX has no {c:?} here"),
        }
    }
    Ok(tokens)
}

/// The words after a `.` that are methods, not names.
const METHODS: [&str; 14] = [
    "MEMBERS",
    "ALLMEMBERS",
    "CHILDREN",
    "PARENT",
    "FIRSTCHILD",
    "LASTCHILD",
    "SIBLINGS",
    "LEVEL",
    "HIERARCHY",
    "DIMENSION",
    "CURRENTMEMBER",
    "DEFAULTMEMBER",
    "NAME",
    "UNIQUENAME",
];

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.at).cloned();
        self.at += 1;
        token
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Token::Word(found)) if found.eq_ignore_ascii_case(word))
    }

    fn is_symbol(&self, symbol: char) -> bool {
        self.peek() == Some(&Token::Symbol(symbol))
    }

    fn word(&mut self, word: &str) -> Result<()> {
        match self.is_word(word) {
            true => {
                self.at += 1;
                Ok(())
            }
            false => bail!("expected {word}, found {}", self.found()),
        }
    }

    fn symbol(&mut self, symbol: char) -> Result<()> {
        match self.is_symbol(symbol) {
            true => {
                self.at += 1;
                Ok(())
            }
            false => bail!("expected {symbol}, found {}", self.found()),
        }
    }

    fn found(&self) -> String {
        match self.peek() {
            None => "the end".to_string(),
            Some(Token::Word(word)) => word.clone(),
            Some(Token::Bracketed(name)) => format!("[{name}]"),
            Some(Token::Key(key)) => format!("&[{key}]"),
            Some(Token::Number(number)) => number.to_string(),
            Some(Token::Text(text)) => format!("{text:?}"),
            Some(Token::Symbol(symbol)) => symbol.to_string(),
        }
    }

    fn select(&mut self) -> Result<Select> {
        if self.is_word("WITH") {
            bail!("WITH is not supported yet");
        }
        self.word("SELECT")?;
        let mut axes = Vec::new();
        while !self.is_word("FROM") {
            let non_empty = self.is_word("NON");
            if non_empty {
                self.word("NON")?;
                self.word("EMPTY")?;
            }
            let set = self.expression()?;
            let mut properties = Vec::new();
            if self.is_word("DIMENSION") {
                self.word("DIMENSION")?;
            }
            if self.is_word("PROPERTIES") {
                self.word("PROPERTIES")?;
                properties = self.names()?;
            }
            self.word("ON")?;
            let number = match self.next() {
                Some(Token::Number(number)) => number as usize,
                Some(Token::Word(word)) => match word.to_ascii_uppercase().as_str() {
                    "COLUMNS" => 0,
                    "ROWS" => 1,
                    "PAGES" => 2,
                    "SECTIONS" => 3,
                    "CHAPTERS" => 4,
                    "AXIS" => {
                        self.symbol('(')?;
                        let Some(Token::Number(number)) = self.next() else {
                            bail!("AXIS takes a number");
                        };
                        self.symbol(')')?;
                        number as usize
                    }
                    other => bail!("{other} is not an axis"),
                },
                _ => bail!("expected an axis after ON"),
            };
            axes.push(Axis {
                number,
                non_empty,
                set,
                properties,
            });
            if self.is_symbol(',') {
                self.at += 1;
            }
        }
        self.word("FROM")?;
        let from = match self.peek() {
            Some(Token::Symbol('(')) => {
                self.at += 1;
                let select = self.select()?;
                self.symbol(')')?;
                From::Select(Box::new(select))
            }
            Some(Token::Bracketed(_) | Token::Word(_)) => match self.next() {
                Some(Token::Bracketed(name) | Token::Word(name)) => From::Cube(name),
                _ => unreachable!("peeked"),
            },
            _ => bail!("expected a cube after FROM, found {}", self.found()),
        };
        let slicer = match self.is_word("WHERE") {
            true => {
                self.at += 1;
                Some(self.expression()?)
            }
            false => None,
        };
        let mut cell_properties = Vec::new();
        if self.is_word("CELL") {
            self.at += 1;
        }
        if self.is_word("PROPERTIES") {
            self.at += 1;
            cell_properties = self.names()?;
        }
        Ok(Select {
            axes,
            from,
            slicer,
            cell_properties,
        })
    }

    /// A list of property names, each the last part of its name, in upper case.
    fn names(&mut self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        loop {
            let last = loop {
                let word = match self.next() {
                    Some(Token::Word(word) | Token::Bracketed(word)) => word.to_ascii_uppercase(),
                    _ => bail!("expected the name of a property"),
                };
                if !self.is_symbol('.') {
                    break word;
                }
                self.at += 1;
            };
            names.push(last);
            if !self.is_symbol(',') {
                return Ok(names);
            }
            self.at += 1;
        }
    }

    fn expression(&mut self) -> Result<Expr> {
        let mut left = self.term()?;
        while self.is_symbol('*') {
            self.at += 1;
            let right = self.term()?;
            left = Expr::Call("CROSSJOIN".to_string(), vec![left, right]);
        }
        Ok(left)
    }

    fn term(&mut self) -> Result<Expr> {
        let mut expr = self.primary()?;
        while self.is_symbol('.') {
            self.at += 1;
            match self.next() {
                Some(Token::Word(word))
                    if METHODS.contains(&word.to_ascii_uppercase().as_str()) || self.is_symbol('(') =>
                {
                    let arguments = match self.is_symbol('(') {
                        true => self.arguments()?,
                        false => Vec::new(),
                    };
                    expr = Expr::Method(Box::new(expr), word.to_ascii_uppercase(), arguments);
                }
                Some(Token::Word(word) | Token::Bracketed(word)) => match &mut expr {
                    Expr::Name(segments) => segments.push(Segment::Name(word)),
                    _ => bail!("a name cannot follow this expression"),
                },
                Some(Token::Key(key)) => match &mut expr {
                    Expr::Name(segments) => segments.push(Segment::Key(key)),
                    _ => bail!("a key cannot follow this expression"),
                },
                _ => bail!("expected a name or a method after ."),
            }
        }
        Ok(expr)
    }

    fn arguments(&mut self) -> Result<Vec<Expr>> {
        self.symbol('(')?;
        let mut arguments = Vec::new();
        if self.is_symbol(')') {
            self.at += 1;
            return Ok(arguments);
        }
        loop {
            if self.is_symbol(',') || self.is_symbol(')') {
                arguments.push(Expr::Empty);
            } else {
                arguments.push(self.expression()?);
            }
            match self.next() {
                Some(Token::Symbol(',')) => continue,
                Some(Token::Symbol(')')) => return Ok(arguments),
                _ => bail!("expected , or ) in a call"),
            }
        }
    }

    fn primary(&mut self) -> Result<Expr> {
        match self.next() {
            Some(Token::Symbol('{')) => {
                let mut items = Vec::new();
                if self.is_symbol('}') {
                    self.at += 1;
                    return Ok(Expr::Set(items));
                }
                loop {
                    items.push(self.expression()?);
                    match self.next() {
                        Some(Token::Symbol(',')) => continue,
                        Some(Token::Symbol('}')) => return Ok(Expr::Set(items)),
                        _ => bail!("expected , or }} in a set"),
                    }
                }
            }
            Some(Token::Symbol('(')) => {
                let mut items = vec![self.expression()?];
                loop {
                    match self.next() {
                        Some(Token::Symbol(',')) => items.push(self.expression()?),
                        Some(Token::Symbol(')')) if items.len() == 1 => return Ok(items.pop().expect("one item")),
                        Some(Token::Symbol(')')) => return Ok(Expr::Tuple(items)),
                        _ => bail!("expected , or ) in a tuple"),
                    }
                }
            }
            Some(Token::Bracketed(name)) => Ok(Expr::Name(vec![Segment::Name(name)])),
            Some(Token::Key(key)) => Ok(Expr::Name(vec![Segment::Key(key)])),
            Some(Token::Number(number)) => Ok(Expr::Number(number)),
            Some(Token::Text(text)) => Ok(Expr::Text(text)),
            Some(Token::Symbol('-')) => match self.next() {
                Some(Token::Number(number)) => Ok(Expr::Number(-number)),
                _ => bail!("expected a number after -"),
            },
            Some(Token::Word(word)) if self.is_symbol('(') => {
                let arguments = self.arguments()?;
                Ok(Expr::Call(word.to_ascii_uppercase(), arguments))
            }
            Some(Token::Word(word)) => match word.to_ascii_uppercase().as_str() {
                "INCLUDE_CALC_MEMBERS"
                | "RECURSIVE"
                | "SELF"
                | "AFTER"
                | "BEFORE"
                | "SELF_AND_AFTER"
                | "SELF_AND_BEFORE"
                | "LEAVES"
                | "ALL"
                | "ASC"
                | "DESC"
                | "BASC"
                | "BDESC" => Ok(Expr::Word(word.to_ascii_uppercase())),
                _ => Ok(Expr::Name(vec![Segment::Name(word)])),
            },
            _ => {
                self.at -= 1;
                bail!("expected an expression, found {}", self.found())
            }
        }
    }
}

/// Parses `text`, one `SELECT`.
pub fn parse(text: &str) -> Result<Select> {
    let mut parser = Parser {
        tokens: tokens(text)?,
        at: 0,
    };
    let select = parser.select()?;
    if parser.is_symbol(';') {
        parser.at += 1;
    }
    if parser.peek().is_some() {
        bail!("expected the end of the statement, found {}", parser.found());
    }
    Ok(select)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pivot_tables_query_is_parsed() {
        let select = parse(
            "SELECT NON EMPTY Hierarchize({DrilldownLevel({[customer].[city].[All]},,,INCLUDE_CALC_MEMBERS)}) \
             DIMENSION PROPERTIES PARENT_UNIQUE_NAME,HIERARCHY_UNIQUE_NAME ON COLUMNS \
             FROM (SELECT ({[day].[year].&[2026]}) ON COLUMNS FROM [sales]) \
             WHERE ([Measures].[qty]) CELL PROPERTIES VALUE, FORMAT_STRING, LANGUAGE",
        )
        .unwrap();
        assert_eq!(select.axes.len(), 1);
        assert!(select.axes[0].non_empty);
        assert_eq!(
            select.axes[0].properties,
            ["PARENT_UNIQUE_NAME", "HIERARCHY_UNIQUE_NAME"]
        );
        let Expr::Call(name, arguments) = &select.axes[0].set else {
            panic!()
        };
        assert_eq!(name, "HIERARCHIZE");
        let Expr::Set(items) = &arguments[0] else { panic!() };
        let Expr::Call(drill, arguments) = &items[0] else {
            panic!()
        };
        assert_eq!(drill, "DRILLDOWNLEVEL");
        assert_eq!(arguments[1], Expr::Empty);
        assert_eq!(arguments[3], Expr::Word("INCLUDE_CALC_MEMBERS".to_string()));
        let From::Select(inner) = &select.from else { panic!() };
        let Expr::Set(items) = &inner.axes[0].set else { panic!() };
        assert_eq!(
            items[0],
            Expr::Name(vec![
                Segment::Name("day".to_string()),
                Segment::Name("year".to_string()),
                Segment::Key("2026".to_string())
            ])
        );
        assert_eq!(select.cell_properties, ["VALUE", "FORMAT_STRING", "LANGUAGE"]);
    }

    #[test]
    fn methods_crossjoins_and_quoted_brackets_are_parsed() {
        let select =
            parse("SELECT [a].[b].[b].Members * {[c].[d].&[x]]y]} ON 0, [e].[f].[All].Children ON ROWS FROM [s];")
                .unwrap();
        let Expr::Call(name, arguments) = &select.axes[0].set else {
            panic!()
        };
        assert_eq!(name, "CROSSJOIN");
        assert!(matches!(&arguments[0], Expr::Method(_, method, _) if method == "MEMBERS"));
        let Expr::Set(items) = &arguments[1] else { panic!() };
        assert_eq!(
            items[0],
            Expr::Name(vec![
                Segment::Name("c".to_string()),
                Segment::Name("d".to_string()),
                Segment::Key("x]y".to_string())
            ])
        );
        assert_eq!(select.axes[1].number, 1);
        assert!(parse("SELECT FROM [s] WHERE").is_err());
        assert_eq!(
            parse("WITH MEMBER x AS 1 SELECT FROM [s]").unwrap_err().to_string(),
            "WITH is not supported yet"
        );
    }
}

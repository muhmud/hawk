use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::OnceLock;

use anyhow::{bail, Result};

use terminal_size::{terminal_size, Height, Width};

use crate::csv;
use crate::grid::{Grid, Screen, Style};
use crate::io::{Echo, Input, Output};
use crate::json::{self, JsonSink};
use crate::keyed::{self, Dialect, KeyedSink, LogfmtSink};
use crate::listen;
use crate::parquet::{self, ParquetSink};
use crate::record::{Layout, Record, Row};
use crate::sqlite;
use crate::stage::{Expr, Reader, Stage};
use crate::text;
use crate::toml::{self, TomlSink};
use crate::value::Value;
use crate::xlsx;
use crate::xml::{self, XmlSink};
use crate::yaml::{self, Editor, YamlSink};

/// How one output is written, beyond its format. A `None` leaves the choice to the
/// command line, and failing that to the format.
#[derive(Clone, Default)]
pub struct Look {
    /// The style of a table, where `None` is the one given to `grid::set_style()`.
    pub style: Option<Style>,
    /// Whether a table of one row and one column is written as the text of its value.
    pub lone_as_text: bool,
    /// What goes between the fields of text.
    pub separator: Option<String>,
    /// Whether JSON is indented over several lines.
    pub pretty: Option<bool>,
    /// Whether the output already holds rows, so that a header row is not written again.
    pub resumed: bool,
    /// CSV, TSV and text: whether a header row is written, as `write { header = false }`
    /// sets it.
    pub header: Option<bool>,
    /// The file the rows were read from, if they are the rows of one file read without
    /// a `rows` path in a format that is edited in place: YAML, TOML, env and
    /// properties. An output that replaces it is edited; see `yaml::Editor`,
    /// `toml::TomlSink` and `keyed::KeyedSink`.
    pub edits: Option<PathBuf>,
    /// YAML: `Source::documents` of the source of the rows, if it is YAML.
    pub documents: Option<Rc<Cell<bool>>>,
    /// JSON: whether the rows are written as one array, e.g. `[{"id":1},\n{"id":2}]`,
    /// and not a row to a line.
    pub array: bool,
}

/// What the command line says about every output.
#[derive(Default)]
pub struct Chosen {
    /// `-O`: what goes between the fields of text, CSV and TSV, for outputs that do not
    /// say.
    pub separator: Option<String>,
    /// `--no-output-header`: whether CSV, TSV and text are written without a header row,
    /// for outputs that do not say.
    pub headerless: bool,
    /// `--pretty` or `--compact`: whether JSON is indented, for outputs that do not say.
    pub pretty: Option<bool>,
    /// `--sort-keys`: whether the keys of objects are written in order, in JSON and YAML.
    pub sort_keys: bool,
    /// `--color`: whether JSON and YAML on standard output are coloured. When `None`, it is if
    /// standard output is a terminal and `NO_COLOR` is not set.
    pub colour: Option<bool>,
}

static CHOSEN: OnceLock<Chosen> = OnceLock::new();

/// Sets what the command line says about every output. It has an effect once.
pub fn choose(chosen: Chosen) {
    let _ = CHOSEN.set(chosen);
}

/// The separator given to `choose()`.
pub fn chosen_separator() -> Option<String> {
    CHOSEN.get().and_then(|chosen| chosen.separator.clone())
}

/// Whether the keys of objects are written in order.
pub fn sort_keys() -> bool {
    CHOSEN.get().is_some_and(|chosen| chosen.sort_keys)
}

/// A data format that hawk reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, clap::ValueEnum)]
pub enum Format {
    Csv,
    /// CSV with a tab between fields.
    Tsv,
    Json,
    Yaml,
    Toml,
    Xml,
    /// A row to a line of `key=value` fields; see `keyed`.
    Logfmt,
    /// A file of `NAME=value` lines, as a shell reads.
    Env,
    /// A file of `key=value` lines, as Java reads.
    Properties,
    /// Lines of fields divided by spaces, as awk reads them.
    Text,
    /// A SQLite database file, which is only read.
    Sqlite,
    Parquet,
    /// A sheet of a spreadsheet file, which is only read; see `xlsx`.
    Xlsx,
    /// A table drawn for a person to read, which is only written; see `grid`.
    Table,
}

impl Format {
    /// The name of the format in a program, the one `named()` takes.
    pub fn name(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Tsv => "tsv",
            Format::Json => "json",
            Format::Yaml => "yaml",
            Format::Toml => "toml",
            Format::Xml => "xml",
            Format::Logfmt => "logfmt",
            Format::Env => "env",
            Format::Properties => "properties",
            Format::Text => "text",
            Format::Sqlite => "sqlite",
            Format::Parquet => "parquet",
            Format::Xlsx => "xlsx",
            Format::Table => "table",
        }
    }

    /// The format called `name` in a program, e.g. `{ format = "json" }`.
    pub fn named(name: &str) -> Option<Format> {
        match name {
            "csv" => Some(Format::Csv),
            "tsv" => Some(Format::Tsv),
            "json" => Some(Format::Json),
            "yaml" => Some(Format::Yaml),
            "toml" => Some(Format::Toml),
            "xml" => Some(Format::Xml),
            "logfmt" => Some(Format::Logfmt),
            "env" => Some(Format::Env),
            "properties" => Some(Format::Properties),
            "text" => Some(Format::Text),
            "sqlite" => Some(Format::Sqlite),
            "xlsx" => Some(Format::Xlsx),
            "parquet" => Some(Format::Parquet),
            "table" => Some(Format::Table),
            _ => None,
        }
    }

    /// The format that the extension of `path` stands for, if it is a known one.
    pub fn of_path(path: &Path) -> Option<Format> {
        // `.env`, and `.env.local` and the like.
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        if name == ".env" || name.starts_with(".env.") {
            return Some(Format::Env);
        }
        match path.extension()?.to_str()? {
            "csv" => Some(Format::Csv),
            "tsv" | "tab" => Some(Format::Tsv),
            "json" | "jsonl" | "ndjson" => Some(Format::Json),
            "yaml" | "yml" => Some(Format::Yaml),
            "toml" => Some(Format::Toml),
            "xml" => Some(Format::Xml),
            "logfmt" => Some(Format::Logfmt),
            "env" => Some(Format::Env),
            "properties" => Some(Format::Properties),
            "txt" | "log" => Some(Format::Text),
            "db" | "sqlite" | "sqlite3" => Some(Format::Sqlite),
            "parquet" | "pq" => Some(Format::Parquet),
            "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" => Some(Format::Xlsx),
            _ => None,
        }
    }

    /// The format that rows read in this format are written in when nothing chooses
    /// one: the same format, or CSV for one that is not text that hawk writes.
    pub fn unchosen(self) -> Format {
        match self {
            Format::Sqlite | Format::Xlsx | Format::Parquet | Format::Table => Format::Csv,
            format => format,
        }
    }

    /// Whether rows written to a file of this format can be followed by more rows in a
    /// later write that adds to it. TOML, XML, Parquet and a table are written whole.
    pub fn appends(self) -> bool {
        !matches!(self, Format::Toml | Format::Xml | Format::Parquet | Format::Table)
    }

    /// A stage that writes the rows pushed into it to `output` in this format. `header`
    /// says whether the source of the rows was said to have a header row, and text is
    /// only written with one if so. `look` is how a table is drawn.
    pub fn sink(self, output: &Output, header: bool, look: Look) -> Result<Box<dyn Stage>> {
        let writer = output.create()?;
        // A table is only fitted to a terminal, so that one written to a file or a pipe
        // keeps every column whole.
        let screen = || match output {
            Output::Stdout if on_terminal() => terminal_size().map(|(Width(width), Height(height))| Screen {
                width: width as usize,
                height: height as usize,
            }),
            _ => None,
        };
        // The file that the output replaces, if it is the one the rows were read from.
        let edited = || match (output, &look.edits) {
            (Output::Replace { target, .. }, Some(read)) if read.canonicalize().is_ok_and(|read| read == *target) => {
                Some(target.clone())
            }
            _ => None,
        };
        let sink: Box<dyn Stage> = match self {
            Format::Table if matches!(output, Output::Stdout) && crate::io::showing() => {
                Box::new(crate::grid::Capture::new(look.lone_as_text))
            }
            Format::Table => Box::new(Grid::new(writer, look, screen())),
            Format::Csv | Format::Tsv => {
                let delimiter = match look.separator.as_deref() {
                    Some(separator) => delimiter(separator)?,
                    None if self == Format::Csv => b',',
                    None => b'\t',
                };
                Box::new(csv::sink(writer, delimiter, written_header(&look, true)))
            }
            Format::Json => {
                let on_screen = matches!(output, Output::Stdout) && on_terminal();
                let pretty = look.pretty.or(CHOSEN.get().and_then(|chosen| chosen.pretty));
                let sink = JsonSink::new(writer, pretty.unwrap_or(on_screen), coloured(output));
                Box::new(match look.array {
                    true => sink.into_array(),
                    false => sink,
                })
            }
            Format::Yaml => match edited() {
                Some(target) => Box::new(Editor::new(writer, target)),
                None => Box::new(YamlSink::new(writer, coloured(output), look.documents.clone())),
            },
            Format::Toml => Box::new(TomlSink::new(writer, edited())),
            Format::Logfmt => Box::new(LogfmtSink::new(writer)),
            Format::Xml => Box::new(XmlSink::new(writer)),
            Format::Parquet if matches!(output, Output::Stdout) && (on_terminal() || crate::io::showing()) => {
                bail!("Parquet is not text, so it is not written to a terminal; write it to a file or a pipe")
            }
            Format::Parquet => Box::new(ParquetSink::new(writer)),
            Format::Env => Box::new(KeyedSink::new(writer, Dialect::Env, edited())),
            Format::Properties => Box::new(KeyedSink::new(writer, Dialect::Properties, edited())),
            Format::Text => Box::new(text::sink(
                writer,
                written_header(&look, header),
                look.separator.as_deref().unwrap_or(" "),
            )),
            Format::Sqlite => bail!("a SQLite database cannot be written; give another format with -o or write()"),
            Format::Xlsx => bail!("a spreadsheet cannot be written; give another format with -o or write()"),
        };
        Ok(match output {
            Output::Stdout => Box::new(Echo::new(sink)),
            _ => sink,
        })
    }
}

/// Whether an output with `look` starts with a header row, where `header` is whether
/// it does when nothing says.
fn written_header(look: &Look, header: bool) -> bool {
    let headerless = CHOSEN.get().is_some_and(|chosen| chosen.headerless);
    !look.resumed && look.header.unwrap_or(header && !headerless)
}

/// The byte that divides the fields of CSV, for `separator` as `-F` or `-O` gives it:
/// one character, or `\t` for a tab.
pub fn delimiter(separator: &str) -> Result<u8> {
    match separator.as_bytes() {
        b"\\t" => Ok(b'\t'),
        [byte] if *byte != b'"' && *byte != b'\n' && *byte != b'\r' => Ok(*byte),
        _ => bail!("the separator of CSV and TSV is one character, or \\t for a tab, not \"{separator}\""),
    }
}

/// A part of the path of an output that differs by row: text, or what a row gives.
pub enum Part {
    Text(String),
    Value(Expr),
}

/// The most files a `Split` holds open at once, unless they are in a format that cannot
/// be added to.
const OPEN_FILES: usize = 256;

/// Writes each row to the file that the row itself names, for `write "out/{customer}.csv"`.
/// A file is emptied the first time a run writes to it, and gets a header row of its own.
///
/// NOTE: at most `OPEN_FILES` files are open at once. The one used longest ago is
/// closed to make room, and is added to if a later row names it. A file whose format
/// cannot be added to, as `Format::appends()` says, is never closed before the end.
pub struct Split {
    parts: Vec<Part>,
    readers: Vec<Option<Reader>>,
    /// The format `write()` was given, if any. Without one, each file has the format of
    /// its extension, or failing that `fallback`.
    chosen: Option<Format>,
    fallback: Format,
    header: bool,
    look: Look,
    layout: Layout,
    /// The open files, each with whether its format can be added to, the one used
    /// longest ago first.
    open: Vec<(String, bool, Box<dyn Stage>)>,
    /// Every file written to in this run.
    written: HashSet<String>,
}

impl Split {
    pub fn new(parts: Vec<Part>, chosen: Option<Format>, fallback: Format, header: bool, look: Look) -> Self {
        Split {
            parts,
            readers: Vec::new(),
            chosen,
            fallback,
            header,
            look,
            layout: Layout::unknown(),
            open: Vec::new(),
            written: HashSet::new(),
        }
    }

    /// The sink for `path`, opened if it is not open.
    fn sink(&mut self, path: String) -> Result<&mut Box<dyn Stage>> {
        if let Some(place) = self.open.iter().position(|(open, ..)| *open == path) {
            let used = self.open.remove(place);
            self.open.push(used);
            return Ok(&mut self.open.last_mut().expect("a file was just put back").2);
        }
        let file = PathBuf::from(&path);
        let format = self.chosen.or_else(|| Format::of_path(&file)).unwrap_or(self.fallback);
        if self.open.len() >= OPEN_FILES {
            if let Some(oldest) = self.open.iter().position(|(_, appends, _)| *appends) {
                self.open.remove(oldest).2.finish()?;
            }
        }
        let resumed = !self.written.insert(path.clone());
        let output = match resumed {
            true => Output::Append(file),
            false => Output::File(file),
        };
        let look = Look {
            resumed,
            ..self.look.clone()
        };
        let mut sink = format.sink(&output, self.header, look)?;
        sink.start(&self.layout)?;
        self.open.push((path, format.appends(), sink));
        Ok(&mut self.open.last_mut().expect("a file was just opened").2)
    }
}

impl Stage for Split {
    fn start(&mut self, layout: &Layout) -> Result<()> {
        for part in &mut self.parts {
            self.readers
                .push(match std::mem::replace(part, Part::Text(String::new())) {
                    Part::Text(text) => {
                        *part = Part::Text(text);
                        None
                    }
                    Part::Value(expr) => Some(Reader::new(expr, layout)?.0),
                });
        }
        self.layout = layout.clone();
        Ok(())
    }

    fn push(&mut self, record: &dyn Record) -> Result<()> {
        let row = Row {
            layout: &self.layout,
            record,
        };
        let mut path = String::new();
        for (part, reader) in self.parts.iter().zip(&mut self.readers) {
            match (part, reader) {
                (_, Some(reader)) => path.push_str(&reader.read(row)?.infer().text()),
                (Part::Text(text), None) => path.push_str(text),
                (Part::Value(_), None) => {}
            }
        }
        if path.is_empty() {
            bail!("write: a row gave an empty file name");
        }
        self.sink(path)?.push(record)
    }

    fn finish(&mut self) -> Result<()> {
        for (_, _, mut sink) in std::mem::take(&mut self.open) {
            sink.finish()?;
        }
        Ok(())
    }
}

/// Whether JSON or YAML written to `output` is coloured: only on standard output, and
/// there as `--color` says, or without it on a terminal unless `NO_COLOR` is set.
fn coloured(output: &Output) -> bool {
    let plain = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    matches!(output, Output::Stdout)
        && CHOSEN
            .get()
            .and_then(|chosen| chosen.colour)
            .unwrap_or_else(|| on_terminal() && !plain)
}

/// Whether standard output is a terminal.
/// Whether standard output is a terminal that rows are written to, which it is not
/// while the full-screen REPL shows them.
pub fn on_terminal() -> bool {
    !crate::io::showing() && io::stdout().is_terminal()
}

/// Where the source being read has got to. A reader keeps it up to date, and it is what
/// a program reads through `at`.
///
/// NOTE: a row is processed by every stage before the next one is read, so this
/// describes the row that any running stage or Lua function was given.
#[derive(Default)]
pub struct Cursor {
    row: Cell<u64>,
    input_row: Cell<u64>,
    /// How many inputs have been entered since the program started. It tells one input
    /// from the next, including across sources.
    entered: Cell<u64>,
    input: RefCell<Option<String>>,
}

impl Cursor {
    /// Called when a reader starts on `input`.
    pub fn enter(&self, input: &Input) {
        self.entered.set(self.entered.get() + 1);
        self.input_row.set(0);
        *self.input.borrow_mut() = Some(input.name());
    }

    /// Called before a reader pushes a row.
    pub fn advance(&self) {
        self.row.set(self.row.get() + 1);
        self.input_row.set(self.input_row.get() + 1);
    }

    /// Makes the current row the one `rows` after it, for a reader that passes rows on
    /// out of order or many at a time.
    pub fn skip(&self, rows: i64) {
        self.row.set(self.row.get().wrapping_add_signed(rows));
        self.input_row.set(self.input_row.get().wrapping_add_signed(rows));
    }

    /// The 1-based number of the current row among those of its source.
    pub fn row(&self) -> u64 {
        self.row.get()
    }

    /// The 1-based number of the current row among those of its input.
    pub fn input_row(&self) -> u64 {
        self.input_row.get()
    }

    pub fn entered(&self) -> u64 {
        self.entered.get()
    }

    /// The name of the current input; see `Input::name()`.
    pub fn input(&self) -> Option<String> {
        self.input.borrow().clone()
    }
}

/// One or more inputs that are read as a single stream.
#[derive(Clone, Debug, Default)]
pub struct Source {
    pub inputs: Vec<Input>,
    /// The format of every input. When `None`, `format()` works it out.
    pub format: Option<Format>,
    /// CSV and text: whether the first row of each input holds the column names. When
    /// `None`, CSV has a header row and text does not.
    pub header: Option<bool>,
    /// CSV and text: column names to use in place of those in the header row, if any.
    pub columns: Option<Vec<String>>,
    /// Text: the string that divides fields. When `None` or a single space, runs of
    /// spaces and tabs do. CSV and TSV: the character that does, as `delimiter()` reads
    /// it.
    pub separator: Option<String>,
    /// CSV, TSV and text: lines that start with this are left out, before the header row
    /// too; see `io::Uncommented`.
    pub comment: Option<String>,
    /// CSV and TSV: what is done with a row whose fields are more or fewer than the
    /// columns. When `None`, it is `Ragged::Warn`.
    pub ragged: Option<Ragged>,
    /// Text: the widths of the fields, when they are at fixed places and not divided.
    pub widths: Option<Vec<usize>>,
    /// Text: what ends a record: a string as `separator` is, or empty for one or more
    /// empty lines. When `None`, a line break does.
    pub record: Option<String>,
    /// JSON and YAML: the path of the rows within a document; see `Hop`.
    pub rows: Option<String>,
    /// JSON and YAML: the name of the column that holds the key of a row found by a
    /// `Hop::Values`. When `None`, it is `key`.
    pub key: Option<String>,
    /// A database: the query whose rows are read.
    pub query: Option<String>,
    /// A database: the table whose rows are read, when there is no `query`. A
    /// spreadsheet: the sheet whose rows are read, when it is not the first.
    pub table: Option<String>,
    /// A listening input: how many connections to read before the input ends. When
    /// `None`, it ends at Ctrl-C.
    pub connections: Option<u64>,
    /// YAML: set by `yaml::read()` when every document of the first input is a mapping,
    /// as in a file of Kubernetes manifests. `YamlSink` then writes each row as a
    /// document.
    pub documents: Rc<Cell<bool>>,
    /// CSV and Parquet: how many threads parse chunks or decode row groups, as
    /// `threads()` of a stream sets it. When `None`, `THREADS` decides.
    pub threads: Rc<Cell<Option<usize>>>,
}

/// What a reader of CSV does with a row whose fields are more or fewer than the
/// columns. A missing field is null, and a field past the last column has no name, so
/// only a row passed on unchanged keeps it.
#[derive(Clone, Copy, Debug, PartialEq, clap::ValueEnum)]
pub enum Ragged {
    /// Say how many rows there were on standard error once an input ends.
    Warn,
    Ignore,
    /// Stop at the first.
    Error,
}

impl Ragged {
    pub fn named(name: &str) -> Option<Ragged> {
        match name {
            "warn" => Some(Ragged::Warn),
            "ignore" => Some(Ragged::Ignore),
            "error" => Some(Ragged::Error),
            _ => None,
        }
    }
}

/// How many threads a source uses when its stream does not say, as `--threads` sets
/// it. 0 is one for each core; see `cores()`.
pub static THREADS: AtomicUsize = AtomicUsize::new(0);

/// One step of the `rows` path of a source, which leads from a document to its rows.
/// `data[].items[]` is `Key(data), Items, Key(items), Items`, and `users.*` is
/// `Key(users), Values`.
///
/// A path that ends in a `Key` gives the rows of the value there: its items if it is
/// an array of objects or arrays, and otherwise the value itself. A path that ends in
/// `Items` or `Values` gives a row for each item or value, whatever it is.
#[derive(Clone, Debug, PartialEq)]
pub enum Hop {
    /// `name`: the value of that key of an object.
    Key(String),
    /// `[]`: each item of an array.
    Items,
    /// `*`: each value of an object. A row found this way also holds its key; see
    /// `keyed()`.
    Values,
}

/// The row for `value`, found under `key` of an object by a `Hop::Values`. An object
/// gets a first field called `name` that holds the key, and fails if it has such a
/// field. Any other value becomes an object of `name` and `value`.
pub fn keyed(name: &str, key: String, value: Value<'static>) -> Result<Value<'static>> {
    let key = (name.to_string(), Value::Str(key.into()));
    Ok(Value::Object(Cow::Owned(match value {
        Value::Object(fields) => {
            let mut fields = fields.into_owned();
            if fields.iter().any(|(field, _)| field == name) {
                bail!("a row already has a field called \"{name}\"; name the column for its key with the \"key\" option of source()");
            }
            fields.insert(0, key);
            fields
        }
        other => vec![key, ("value".to_string(), other)],
    })))
}

/// How many threads to work with, as `THREADS` sets it.
pub fn threads() -> usize {
    match THREADS.load(AtomicOrdering::Relaxed) {
        0 => cores(),
        threads => threads,
    }
}

/// How many cores hawk may run on: the cores that Linux lists, and at most what
/// `available_parallelism()` gives, which counts both threads of a core.
///
/// NOTE: two threads of one core share its units, so a second thread on a core adds
/// memory, a chunk or row group in flight, and little speed.
pub fn cores() -> usize {
    static CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CORES.get_or_init(|| {
        let allowed = std::thread::available_parallelism().map_or(1, usize::from);
        // Both threads of a core list the same threads, e.g. "0,4" for cpu0 and cpu4, so
        // a core is counted once.
        let listed: std::collections::HashSet<String> = std::fs::read_dir("/sys/devices/system/cpu")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.strip_prefix("cpu")
                    .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
            })
            .filter_map(|entry| std::fs::read_to_string(entry.path().join("topology/core_cpus_list")).ok())
            .collect();
        match listed.len() {
            0 => allowed,
            cores => cores.min(allowed),
        }
    })
}

impl Source {
    /// The names of the columns of the first input, from its header row, first object
    /// or schema, without reading the rest. `None` for a format or an input this does
    /// not look into, such as standard input.
    pub fn peek_columns(&self) -> Option<Vec<String>> {
        if let Some(columns) = &self.columns {
            return Some(columns.clone());
        }
        let Some(crate::io::Input::File(path)) = self.inputs.first() else {
            return None;
        };
        let first_line = || -> Option<String> {
            let file = std::fs::File::open(path).ok()?;
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(file), &mut line).ok()?;
            Some(line)
        };
        match self.format() {
            Format::Csv | Format::Tsv if self.header != Some(false) => {
                let delimiter = match (&self.separator, self.format()) {
                    (Some(separator), _) => delimiter(separator).ok()?,
                    (None, Format::Tsv) => b'\t',
                    (None, _) => b',',
                };
                let line = first_line()?;
                let mut reader = ::csv::ReaderBuilder::new()
                    .has_headers(false)
                    .delimiter(delimiter)
                    .from_reader(line.as_bytes());
                let record = reader.records().next()?.ok()?;
                Some(record.iter().map(str::to_string).collect())
            }
            Format::Json => {
                let value: serde_json::Value = serde_json::from_str(first_line()?.trim()).ok()?;
                Some(value.as_object()?.keys().cloned().collect())
            }
            Format::Parquet => {
                use ::parquet::file::reader::FileReader;
                let file = std::fs::File::open(path).ok()?;
                let reader = ::parquet::file::reader::SerializedFileReader::new(file).ok()?;
                let schema = reader.metadata().file_metadata().schema_descr_ptr();
                Some(
                    schema
                        .root_schema()
                        .get_fields()
                        .iter()
                        .map(|field| field.name().to_string())
                        .collect(),
                )
            }
            _ => None,
        }
    }

    /// How many threads to read with; see `threads`.
    pub fn threads(&self) -> usize {
        // A live stream reads on the thread that runs its stages; see `crate::live::idle()`.
        if crate::live::following() {
            return 1;
        }
        match self.threads.get() {
            Some(0) => cores(),
            Some(threads) => threads,
            None => threads(),
        }
    }

    /// The steps of `rows`. Without `rows` there are none.
    pub fn hops(&self) -> Result<Vec<Hop>> {
        let mut hops = Vec::new();
        let Some(rows) = &self.rows else {
            return Ok(hops);
        };
        for part in rows.split('.') {
            let name = part.trim_end_matches("[]");
            match name {
                "*" if name.len() == part.len() => hops.push(Hop::Values),
                "" if name.len() == part.len() => bail!("source: bad \"rows\" path \"{rows}\""),
                name if name.contains(['[', ']', '*']) => bail!("source: bad \"rows\" path \"{rows}\""),
                "" => {}
                name => hops.push(Hop::Key(name.to_string())),
            }
            hops.extend(std::iter::repeat_n(Hop::Items, (part.len() - name.len()) / 2));
        }
        Ok(hops)
    }

    /// The name of the column that holds the key of a row found by a `Hop::Values`.
    pub fn key(&self) -> &str {
        self.key.as_deref().unwrap_or("key")
    }

    /// The format of the inputs: the one given, or the one the first input's extension
    /// stands for, or text. Standard input is JSON if it starts with `{` or `[`, and a
    /// listening input is JSON.
    /// NOTE: for standard input this waits for the first input to arrive.
    pub fn format(&self) -> Format {
        let detected = || match self.inputs.first() {
            Some(Input::File(path)) => Format::of_path(crate::io::uncompressed(path)),
            Some(Input::Stdin) if Input::stdin_looks_like_json() => Some(Format::Json),
            Some(Input::Listen(_)) => Some(Format::Json),
            Some(Input::Bytes(_, bytes)) => bytes
                .iter()
                .find(|byte| !byte.is_ascii_whitespace())
                .is_some_and(|byte| matches!(byte, b'{' | b'['))
                .then_some(Format::Json),
            _ => None,
        };
        self.format.or_else(detected).unwrap_or(Format::Text)
    }

    /// Opens `input` for a reader of rows. `header` says whether the reader takes the
    /// first line of an input as a header row.
    pub fn open(&self, input: &Input, header: bool) -> Result<Box<dyn Read>> {
        let reader = match input {
            Input::Listen(address) => listen::open(address, header, self.connections)?,
            input => input.opened(header)?,
        };
        Ok(match &self.comment {
            Some(prefix) => {
                let quotes = matches!(self.format(), Format::Csv | Format::Tsv);
                Box::new(crate::io::Uncommented::new(reader, prefix, quotes))
            }
            None => reader,
        })
    }

    /// Pushes every row of every input into `stage`, keeping `cursor` up to date.
    pub fn run(&self, cursor: &Cursor, stage: &mut dyn Stage) -> Result<()> {
        cursor.row.set(0);
        if self.inputs.is_empty() {
            bail!("there is no input; give hawk files to read, or use source()");
        }
        let format = self.format();
        if (self.rows.is_some() || self.key.is_some())
            && !matches!(format, Format::Json | Format::Yaml | Format::Toml | Format::Xml)
        {
            bail!("source: \"rows\" and \"key\" apply to JSON, YAML, TOML and XML only");
        }
        if self.columns.is_some() && matches!(format, Format::Json | Format::Yaml | Format::Toml) {
            bail!("source: \"columns\" applies to CSV and text only");
        }
        if self.separator.is_some() && !matches!(format, Format::Text | Format::Csv | Format::Tsv) {
            bail!("source: \"separator\" (-F) applies to CSV, TSV and text only");
        }
        if self.comment.is_some() && !matches!(format, Format::Text | Format::Csv | Format::Tsv) {
            bail!("source: \"comment\" applies to CSV, TSV and text only");
        }
        if self.comment.as_deref() == Some("") {
            bail!("source: \"comment\" cannot be empty");
        }
        if self.ragged.is_some() && !matches!(format, Format::Csv | Format::Tsv) {
            bail!("source: \"ragged\" applies to CSV and TSV only");
        }
        if (self.widths.is_some() || self.record.is_some()) && format != Format::Text {
            bail!("source: \"widths\" and \"record\" apply to text only");
        }
        if self.query.is_some() && format != Format::Sqlite {
            bail!("source: \"query\" applies to a database only");
        }
        if self.table.is_some() && !matches!(format, Format::Sqlite | Format::Xlsx) {
            bail!("source: \"table\" applies to a database and a spreadsheet only");
        }
        if self.connections.is_some() && !self.inputs.iter().any(|input| matches!(input, Input::Listen(_))) {
            bail!("source: \"connections\" applies to an input that listens, e.g. tcp://:9000");
        }
        match format {
            Format::Table => bail!("a drawn table cannot be read; it is an output format"),
            Format::Sqlite => sqlite::read(self, cursor, stage),
            Format::Xlsx => xlsx::read(self, cursor, stage),
            Format::Parquet => parquet::read(self, cursor, stage),
            Format::Csv | Format::Tsv => {
                let delimiter = match self.separator.as_deref() {
                    Some(separator) => delimiter(separator).map_err(|error| anyhow::anyhow!("source: {error}"))?,
                    None if format == Format::Csv => b',',
                    None => b'\t',
                };
                csv::read(self, cursor, stage, delimiter)
            }
            Format::Json => json::read(self, cursor, stage),
            Format::Yaml => yaml::read(self, cursor, stage),
            Format::Toml => toml::read(self, cursor, stage),
            Format::Xml => xml::read(self, cursor, stage),
            Format::Logfmt => keyed::read_logfmt(self, cursor, stage),
            Format::Env => keyed::read(self, cursor, stage, Dialect::Env),
            Format::Properties => keyed::read(self, cursor, stage, Dialect::Properties),
            Format::Text => text::read(self, cursor, stage),
        }
    }
}

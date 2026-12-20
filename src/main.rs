use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{anyhow, bail, Context, Result};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::Parser;

use hawk::format::{Format, Source};
use hawk::io::Input;
use hawk::script::parts::{self, Part};
use hawk::script::Program;
use hawk::{blocks, format, grid, io, native, script, size};

/// Makes glibc's allocator keep freed memory for reuse. A row group's columns are
/// buffers of hundreds of kilobytes, and each is then memory the process already has,
/// which the system need not zero again.
///
/// NOTE: a buffer larger than 32 MB is still mapped, and freed memory stays with the
/// process until an arena has 1 GB free at its top.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn keep_freed_memory() {
    const M_TRIM_THRESHOLD: i32 = -1;
    const M_MMAP_THRESHOLD: i32 = -3;
    extern "C" {
        fn mallopt(param: i32, value: i32) -> i32;
    }
    // SAFETY: `mallopt()` only sets the allocator's parameters, and is called before
    // any other thread starts.
    unsafe {
        mallopt(M_MMAP_THRESHOLD, 32 << 20);
        mallopt(M_TRIM_THRESHOLD, 1 << 30);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn keep_freed_memory() {}

/// Process data with a short Lua program.
///
///   hawk '{ 1, 3 }' access.log
///   hawk '{ "customer", "qty" }' orders.csv
///   hawk 'where "qty > 1" { "customer" }' orders.csv
///   hawk 'where "customer.country == [[UK]]"' orders.json
///   hawk -f report.lua orders.csv
#[derive(Parser, Debug)]
#[command(name = "hawk", version, verbatim_doc_comment)]
struct Args {
    /// Read the program from a file instead of the first argument. Each -f is a part of the
    /// program, which runs beside the others with variables of its own, as does what follows
    /// each line such as `-- hawk::api` in a file
    #[arg(short = 'f', long = "file", value_name = "SCRIPT")]
    files: Vec<PathBuf>,

    /// The input has no header row (default for text)
    #[arg(long = "no-header")]
    no_header: bool,

    /// The input has a header row (default for csv)
    #[arg(short = 'H', long = "header", conflicts_with = "no_header")]
    header: bool,

    /// What divides the fields of text input: one character, \t for a tab, or a
    /// regular expression (default: runs of spaces and tabs). For csv and tsv, one
    /// character
    #[arg(short = 'F', long = "separator", value_name = "SEPARATOR")]
    separator: Option<String>,

    /// Leave out lines of csv, tsv or text input that start with this, e.g. '#'
    #[arg(long, value_name = "PREFIX")]
    comment: Option<String>,

    /// What to do with a csv row whose fields are more or fewer than the columns:
    /// warn, ignore or error (default: warn)
    #[arg(long, value_name = "WHAT")]
    ragged: Option<format::Ragged>,

    /// The widths of the fields of text input that has them at fixed places, e.g.
    /// 8,12,4
    #[arg(long, value_name = "WIDTHS", value_delimiter = ',', conflicts_with = "separator")]
    widths: Option<Vec<usize>>,

    /// What ends a record of text input, as -F is given (default: a line break);
    /// empty for records divided by empty lines
    #[arg(short = 'R', long = "record-separator", value_name = "SEPARATOR")]
    record_separator: Option<String>,

    /// The format of the input (default: by file extension; standard input is json
    /// if it starts with a JSON object or array; otherwise text)
    #[arg(short = 'i', long = "input-format", value_name = "FORMAT", value_parser = formats(&["csv", "tsv", "json", "yaml", "toml", "xml", "logfmt", "env", "properties", "text", "sqlite", "xlsx", "parquet"]))]
    input_format: Option<Format>,

    /// A database: the query whose rows are read
    #[arg(long, value_name = "SQL")]
    query: Option<String>,

    /// A database: the table whose rows are read. A spreadsheet: the sheet
    #[arg(long, value_name = "NAME")]
    table: Option<String>,

    /// An input that listens, e.g. tcp://:9000: stop after this many connections
    #[arg(long, value_name = "COUNT")]
    connections: Option<u64>,

    /// How many threads read a CSV, TSV or Parquet file (default: one for each core)
    #[arg(short = 'j', long, value_name = "COUNT", value_parser = clap::value_parser!(u32).range(1..))]
    threads: Option<u32>,

    /// Read and run Lua a line at a time; every argument is then an input file
    #[arg(long)]
    repl: bool,

    /// Write what the program gives back into the file it read, in that file's format,
    /// running the program on each file in turn. A file is replaced only if its run
    /// succeeds, and a program that gives no stream leaves it empty
    #[arg(short = 'u', long = "update")]
    update: bool,

    /// The memory that snapshots may hold, e.g. 512M or 4G; past it, their blocks are
    /// written to files in --temp-dir (default: half the machine's memory)
    #[arg(long, value_name = "SIZE", value_parser = size)]
    memory: Option<usize>,

    /// Where snapshots past --memory are written (default: $TMPDIR, or /tmp)
    #[arg(long = "temp-dir", value_name = "DIR")]
    temp_dir: Option<PathBuf>,

    /// The format of standard output (default: table on a terminal, where one value
    /// alone is written as text; otherwise the format of the input)
    #[arg(short = 'o', long = "output-format", value_name = "FORMAT", value_parser = formats(&["csv", "tsv", "json", "yaml", "toml", "xml", "logfmt", "env", "properties", "text", "parquet", "table"]))]
    output_format: Option<Format>,

    /// What goes between the fields of text, csv or tsv output (default: the
    /// separator given with -F, or a space for text)
    #[arg(short = 'O', long = "output-separator", value_name = "SEPARATOR")]
    output_separator: Option<String>,

    /// Write csv, tsv and text output without a header row
    #[arg(long = "no-output-header")]
    no_output_header: bool,

    /// Indent JSON output over several lines (default on a terminal)
    #[arg(long, conflicts_with = "compact")]
    pretty: bool,

    /// Write each row of JSON output on one line
    #[arg(long)]
    compact: bool,

    /// Write the keys of objects in order, in JSON and YAML output
    #[arg(short = 'S', long = "sort-keys")]
    sort_keys: bool,

    /// Colour JSON and YAML output (default: auto, which colours on a terminal unless
    /// NO_COLOR is set)
    #[arg(long = "color", alias = "colour", value_name = "WHEN", default_value = "auto", value_parser = ["auto", "always", "never"])]
    color: String,

    /// Exit with status 1 if no row is written to standard output, or the last one is
    /// a single value that is null or false
    #[arg(short = 'e', long = "exit-status")]
    exit_status: bool,

    /// How a table is drawn
    #[arg(long = "table-style", value_name = "STYLE", default_value = "box", value_parser = PossibleValuesParser::new(grid::STYLE_NAMES))]
    table_style: String,

    /// Do not show a table that is too large for the terminal in a pager
    #[arg(long = "no-pager")]
    no_pager: bool,

    /// Name on standard error each lambda that Lua runs, because hawk cannot work it
    /// out itself, and why
    #[arg(long)]
    explain: bool,

    /// Set a name the program can read, e.g. -v min=5; a value that looks like a
    /// number is one
    #[arg(short = 'v', long = "var", value_name = "NAME=VALUE", value_parser = variable)]
    vars: Vec<(String, String)>,

    /// The program, unless -f is given, then the input files (default: standard input)
    #[arg(value_name = "PROGRAM | FILE")]
    args: Vec<String>,
}

/// Reads the name of a format that is one of `names`, which are the formats that can
/// be read, or those that can be written.
fn formats(names: &'static [&'static str]) -> impl TypedValueParser<Value = Format> {
    PossibleValuesParser::new(names).map(|name| Format::named(&name).expect("the names are those of formats"))
}

/// The program that is short for `PASS_ON`, as in `hawk . orders.csv`.
const IDENTITY: &str = ".";

/// The program that writes its input as it is. It is run for `IDENTITY`, and when no
/// program is given and standard input is not a terminal.
const PASS_ON: &str = "return input";

/// Reads `name=value`, where the name is one a Lua program can use.
fn variable(text: &str) -> Result<(String, String), String> {
    let named = text.split_once('=').filter(|(name, _)| {
        let mut letters = name.chars();
        letters
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && letters.all(|letter| letter.is_ascii_alphanumeric() || letter == '_')
    });
    match named {
        Some((name, value)) => Ok((name.to_string(), value.to_string())),
        None => Err("expected NAME=VALUE, where NAME is letters, digits and _".to_string()),
    }
}

/// Half of the machine's memory, from `/proc/meminfo`, where there is one.
fn half_the_memory() -> Option<usize> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find(|line| line.starts_with("MemTotal:"))?;
    let kilobytes: usize = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kilobytes * 1024 / 2)
}

/// Serves hawk's tools to an AI assistant over MCP, on standard input and output. It
/// offers `run` and `describe`, which use the files of the root alone. A program given
/// with -f runs first, and its `mcp()` adds the tools of a model.
///
///   claude mcp add -s user hawk -- hawk mcp
#[derive(Parser, Debug)]
#[command(name = "hawk mcp", verbatim_doc_comment)]
struct Mcp {
    /// The folder whose files the tools may read, and paths are relative to (default:
    /// the current folder, unless it is / or the home folder)
    #[arg(long, value_name = "DIR")]
    root: Option<PathBuf>,

    /// Let programs write files in the root
    #[arg(long)]
    write: bool,

    /// Let programs use files and folders whose names start with ".", such as .env
    #[arg(long)]
    hidden: bool,

    /// A program that calls mcp() to serve a model's streams too
    #[arg(short = 'f', long = "file", value_name = "SCRIPT")]
    file: Option<PathBuf>,
}

/// The current folder, as the root of `hawk mcp` given no `--root`. An assistant starts
/// `hawk mcp` in a folder of its choosing, so / and the home folder are refused for
/// holding too much, such as keys and other projects.
fn default_root() -> Result<PathBuf> {
    let current = std::env::current_dir()?.canonicalize()?;
    let home = std::env::var_os("HOME").and_then(|home| PathBuf::from(home).canonicalize().ok());
    if current.parent().is_none() || home.as_ref() == Some(&current) {
        bail!(
            "{} holds too much to serve by default; give --root {0} to serve it, or --root with a folder below it",
            current.display()
        );
    }
    Ok(current)
}

/// Runs `hawk mcp`; see `Mcp`.
fn mcp(args: Mcp) -> Result<()> {
    let root = match args.root {
        Some(root) => root,
        None => default_root()?,
    };
    io::confine(&root, args.write, args.hidden)?;
    std::env::set_current_dir(&root).with_context(|| format!("cannot use {}", root.display()))?;
    hawk::http::replies()?;
    let Some(path) = args.file else {
        return script::mcp::serve_files();
    };
    let mut parts = parts::split(vec![read_program(&path)?])?;
    if parts.len() > 1 {
        bail!("hawk mcp takes a program of one part, and this has {}", parts.len());
    }
    let program = parts.remove(0).program();
    script::run(&program, Source::default(), None, None, &[], None)?;
    if !hawk::http::serving_stdio() {
        bail!("{} did not call mcp(), so it serves nothing", path.display());
    }
    Ok(())
}

fn main() -> ExitCode {
    keep_freed_memory();
    if std::env::args().nth(1).as_deref() == Some("mcp") {
        let args = Mcp::parse_from(std::env::args().skip(1));
        return match mcp(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("hawk mcp: {}", script::message(&error));
                ExitCode::FAILURE
            }
        };
    }
    let args = Args::parse();
    let exit_status = args.exit_status;
    let result = run(args);
    // The program called `exit()`. An error it raised to stop the run is not reported.
    if let Some(status) = io::exit_status() {
        return ExitCode::from(status as u8);
    }
    match result {
        Ok(()) if exit_status && !io::gave_a_result() => ExitCode::FAILURE,
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if is_broken_pipe(&error) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hawk: {}", script::message(&error));
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<()> {
    if let Some(bytes) = args.memory.or_else(half_the_memory) {
        blocks::set_budget(bytes);
    }
    blocks::set_directory(args.temp_dir.clone().unwrap_or_else(std::env::temp_dir));
    grid::set_style(&args.table_style);
    grid::allow_pager(!args.no_pager);
    let pretty = match (args.pretty, args.compact) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    };
    format::choose(format::Chosen {
        separator: args.output_separator.as_deref().map(unescaped),
        headerless: args.no_output_header,
        pretty,
        sort_keys: args.sort_keys,
        colour: match args.color.as_str() {
            "always" => Some(true),
            "never" => Some(false),
            _ => None,
        },
    });
    let mut files = args.args.into_iter();
    let programs = match &args.files[..] {
        paths @ [_, ..] => paths.iter().map(|path| read_program(path)).collect::<Result<_>>()?,
        [] if args.repl => Vec::new(),
        [] => {
            let text = match files.next() {
                Some(text) if text.trim() == IDENTITY => PASS_ON.to_string(),
                Some(text) => text,
                None if std::io::stdin().is_terminal() => bail!("no program given; see --help"),
                None => PASS_ON.to_string(),
            };
            vec![Program {
                name: "=program".to_string(),
                text,
            }]
        }
    };
    let parts = parts::split(programs)?;
    let whole = |mut parts: Vec<Part>, what: &str| match parts.len() {
        0 | 1 => Ok(parts.pop().map(Part::program)),
        count => Err(anyhow!("{what} takes a program of one part, and this has {count}")),
    };
    let mut inputs: Vec<Input> = files.map(|file| Input::named(&file)).collect();
    if inputs.is_empty() && !args.repl {
        inputs.push(Input::Stdin);
    }
    native::EXPLAIN.store(args.explain, std::sync::atomic::Ordering::Relaxed);
    if let Some(threads) = args.threads {
        format::THREADS.store(threads as usize, std::sync::atomic::Ordering::Relaxed);
    }
    let header = match (args.header, args.no_header) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    };
    let source = Source {
        inputs,
        format: args.input_format,
        header,
        separator: args.separator,
        comment: args.comment,
        ragged: args.ragged,
        widths: args.widths,
        record: args.record_separator,
        query: args.query,
        table: args.table,
        connections: args.connections,
        ..Default::default()
    };
    if args.update {
        if args.repl {
            bail!("-u cannot be used with --repl");
        }
        let program = whole(parts, "-u")?.expect("a run that is not interactive has a program");
        return update(&program, source, header, args.output_format, &args.vars);
    }
    if args.repl {
        let first = whole(parts, "--repl")?;
        return script::repl::run(first.as_ref(), source, header, args.output_format, &args.vars);
    }
    parts::run(parts, source, header, args.output_format, &args.vars)
}

/// Runs `program` on each file of `source` alone, writing what it gives back into the
/// file; see `-u`. It stops at the first file that fails, which is left as it was.
fn update(
    program: &Program,
    source: Source,
    header: Option<bool>,
    output: Option<Format>,
    vars: &[(String, String)],
) -> Result<()> {
    for input in &source.inputs {
        let path = match input {
            Input::File(path) => path,
            Input::Stdin => bail!("-u rewrites the files it is given, and was given none"),
            other => bail!("-u rewrites files, and {} is not one", other.name()),
        };
        let format = source.format.or_else(|| Format::of_path(path));
        if let Some(read_only @ (Format::Sqlite | Format::Xlsx)) = format {
            bail!(
                "-u cannot rewrite {}, as hawk only reads {} files",
                path.display(),
                read_only.name()
            );
        }
        if let Some(output) = output.filter(|output| Some(*output) != format) {
            bail!(
                "-u writes {} back in its own format, so -o {} cannot be used",
                path.display(),
                output.name()
            );
        }
        let alone = Source {
            inputs: vec![input.clone()],
            ..source.clone()
        };
        script::run(
            program,
            alone,
            header,
            output,
            vars,
            Some((path.clone(), source.format)),
        )
        .with_context(|| path.display().to_string())?;
    }
    Ok(())
}

/// `text` with `\t` and `\n` read as a tab and a line break, as a shell passes them
/// unchanged.
fn unescaped(text: &str) -> String {
    text.replace("\\t", "\t").replace("\\n", "\n")
}

/// The program in the file `path`.
fn read_program(path: &Path) -> Result<Program> {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(Program {
        name: format!("@{}", path.display()),
        text: without_shebang(text),
    })
}

/// Blanks a leading `#!` line, which Lua cannot parse. The line break is kept so that
/// line numbers in errors still match the file.
fn without_shebang(text: String) -> String {
    match text.starts_with('#') {
        true => text.find('\n').map_or(String::new(), |end| text[end..].to_string()),
        false => text,
    }
}

/// Whether `error` is a write to a closed pipe, as when the output goes to `head`.
fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let kind = if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            Some(error.kind())
        } else if let Some(error) = cause.downcast_ref::<serde_json::Error>() {
            error.io_error_kind()
        } else {
            match cause.downcast_ref::<::csv::Error>().map(::csv::Error::kind) {
                Some(::csv::ErrorKind::Io(error)) => Some(error.kind()),
                _ => None,
            }
        };
        kind == Some(std::io::ErrorKind::BrokenPipe)
    })
}

mod csv;
mod format;
mod io;
mod json;
mod path;
mod record;
mod script;
mod stage;
mod value;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Parser;

use crate::format::{Format, Source};
use crate::io::Input;
use crate::script::Program;

/// Process data with a short Lua program.
///
///   hawk '{ "customer", "qty" }' orders.csv
///   hawk 'where "qty > 1" { "customer" }' orders.csv
///   hawk 'where "customer.country == [[UK]]"' orders.json
///   hawk -f report.lua orders.csv
#[derive(Parser, Debug)]
#[command(name = "hawk", version, verbatim_doc_comment)]
struct Args {
    /// Read the program from a file instead of the first argument
    #[arg(short = 'f', long = "file", value_name = "SCRIPT")]
    file: Option<PathBuf>,

    /// The input has no header row
    #[arg(short = 'H', long = "no-header")]
    no_header: bool,

    /// The format of the input (default: by file extension; standard input is JSON
    /// if it starts with { or [; otherwise csv)
    #[arg(short = 'i', long = "input-format", value_name = "FORMAT")]
    input_format: Option<Format>,

    /// The format of standard output (default: the format of the input)
    #[arg(short = 'o', long = "output-format", value_name = "FORMAT")]
    output_format: Option<Format>,

    /// The program, unless -f is given, then the input files (default: standard input)
    #[arg(value_name = "PROGRAM | FILE")]
    args: Vec<String>,
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if is_broken_pipe(&error) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hawk: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<()> {
    let mut files = args.args.into_iter();
    let program = match &args.file {
        Some(path) => {
            let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
            Program {
                name: format!("@{}", path.display()),
                text: without_shebang(text),
            }
        }
        None => match files.next() {
            Some(text) => Program {
                name: "=program".to_string(),
                text,
            },
            None => bail!("no program given; see --help"),
        },
    };
    let mut inputs: Vec<Input> = files.map(|file| Input::File(PathBuf::from(file))).collect();
    if inputs.is_empty() {
        inputs.push(Input::Stdin);
    }
    let header = !args.no_header;
    script::run(
        &program,
        Source {
            inputs,
            format: args.input_format,
            header,
            columns: None,
            rows: None,
        },
        header,
        args.output_format,
    )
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

mod csv;
mod record;
mod script;
mod stage;
mod value;

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Parser;

use crate::csv::{CsvSource, Input};
use crate::script::Program;

/// Process data with a short Lua program.
///
///   hawk '{ "customer", "qty" }' orders.csv
///   hawk 'where "qty > 1" { "customer" }' orders.csv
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
        CsvSource {
            inputs,
            header,
            columns: None,
        },
        header,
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
        let io_error =
            cause
                .downcast_ref::<io::Error>()
                .or_else(|| match cause.downcast_ref::<::csv::Error>()?.kind() {
                    ::csv::ErrorKind::Io(io_error) => Some(io_error),
                    _ => None,
                });
        io_error.is_some_and(|io_error| io_error.kind() == io::ErrorKind::BrokenPipe)
    })
}
